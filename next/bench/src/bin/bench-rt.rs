use std::future::poll_fn;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use bench::{Probe, Sizes, ns_since, percentiles};

fn main() {
    let args = bench::Args::parse();
    let sizes = Sizes::from_args();
    match args.scenario.as_str() {
        "noop" => rt::block_on(async {}),
        "block_on" => {
            let p = Probe::start();
            for _ in 0..sizes.spawn {
                std::hint::black_box(rt::block_on(std::future::ready(1)));
            }
            p.finish(sizes.spawn);
        }
        "timers" => rt::block_on(async {
            let n = sizes.timers.div_ceil(1000);
            let mut samples = Vec::with_capacity(n);
            let p = Probe::start();
            for _ in 0..n {
                let at = Instant::now() + Duration::from_millis(1);
                rt::sleep_until(at).await;
                samples.push(ns_since(at) / 1000);
            }
            p.finish(n);
            percentiles("late_us", &mut samples);
        }),
        "blocking" => rt::block_on(async {
            let mut samples = Vec::with_capacity(sizes.blocking);
            let p = Probe::start();
            for _ in 0..sizes.blocking {
                let completed = rt::work(rt::Qos::Default, Instant::now)
                    .expect("submit")
                    .await;
                samples.push(ns_since(completed));
            }
            p.finish(sizes.blocking);
            percentiles("wake_ns", &mut samples);
        }),
        "idle" => rt::block_on(async {
            let p = Probe::start();
            rt::sleep(bench::idle_window()).await;
            p.finish(0);
        }),
        "ready" | "ready_loaded" => ready(
            sizes.seq,
            if args.scenario == "ready_loaded" {
                16
            } else {
                0
            },
        ),
        other => bench::unsupported(other),
    }
}

fn ready(n: usize, workers: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let socket = TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
    let mut peer = listener.accept().expect("accept").0;
    socket.set_nodelay(true).expect("nodelay");
    peer.set_nodelay(true).expect("peer nodelay");
    #[cfg(windows)]
    let event = signal_event();
    #[cfg(windows)]
    let signal = event.try_clone().expect("clone event");
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut byte = [0];
            for _ in 0..n {
                if peer.read_exact(&mut byte).is_err() || peer.write_all(&byte).is_err() {
                    break;
                }
                #[cfg(windows)]
                {
                    use std::os::windows::io::AsRawHandle as _;
                    // SAFETY: the signaling thread owns a duplicate of the live event.
                    let set = unsafe {
                        windows_sys::Win32::System::Threading::SetEvent(signal.as_raw_handle())
                    };
                    assert_ne!(set, 0, "signal event");
                }
            }
        });
        bench::with_load(workers, || {
            rt::block_on(async move {
                #[cfg(windows)]
                let mut input =
                    rt::Ready::new(event, rt::Interest::Read, rt::Qos::Default).expect("wait");
                #[cfg(unix)]
                let mut input = rt::Ready::new(
                    socket.try_clone().expect("socket"),
                    rt::Interest::Read,
                    rt::Qos::Default,
                )
                .expect("wait");
                let mut socket = socket;
                let mut samples = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let now = Instant::now();
                    socket.write_all(&[1]).expect("ping");
                    poll_fn(|cx| input.poll_ready(cx))
                        .await
                        .expect("socket ready");
                    socket.read_exact(&mut [0]).expect("pong");
                    samples.push(ns_since(now));
                }
                p.finish(n);
                percentiles("wake_rtt_ns", &mut samples);
            });
        });
    });
}

#[cfg(windows)]
fn signal_event() -> std::os::windows::io::OwnedHandle {
    use std::os::windows::io::FromRawHandle as _;
    // SAFETY: null optional security attributes and name create an unnamed auto-reset event.
    let event = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
        )
    };
    assert!(!event.is_null(), "create event");
    // SAFETY: the new event handle belongs to the caller.
    unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(event) }
}
