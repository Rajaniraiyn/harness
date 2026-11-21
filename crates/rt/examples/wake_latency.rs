//! Wake latency probe (Windows): how long a wake takes to reach the code it
//! wakes, one event at a time, as a histogram.
//!
//! `wake_latency <mode> [events] [gap_us] [idle_s]`, an event every `gap_us`
//! (slept from 2 ms up, spun below); with `idle_s`, it then sits idle for
//! 20 s (spare threads time out) and reports the process's CPU time over
//! the next `idle_s` seconds and its pid (for an outside thread count):
//! - `task`: readiness → poll. 64 loopback TCP pairs, each client registered
//!   readable with `rt` and read by a spawned task; one byte goes to a random
//!   pair, timed from just before the write to the task's read.
//! - `block`: the same, but one `rt::run` future on its own thread reads all
//!   pairs (no lane involved).
//! - `tp`: submit → callback of a bare private Thread Pool work object.
//! - `condvar`: notify → wake of a thread parked on a `Condvar` (how the
//!   Linux lane threads park).
//! - `load <threads> <secs>`: spin `threads` threads, to run beside another
//!   instance (other processes keeping every core busy).

#[cfg(windows)]
fn main() {
    win::main();
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::OwnedSocket;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::{
        CreateThreadpool, CreateThreadpoolWork, GetCurrentProcess, GetProcessTimes,
        PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE, PTP_CALLBACK_INSTANCE, PTP_WORK, ProcessPowerThrottling,
        SetProcessInformation, SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3,
    };

    /// Nanoseconds since the first call (one clock for every thread).
    fn now() -> u64 {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    /// When the woken side saw the event (0 = not yet).
    static SEEN: AtomicU64 = AtomicU64::new(0);

    fn see() {
        SEEN.store(now(), Ordering::Release);
    }

    /// Full speed however the probe was launched (a windowless shell gets `EcoQoS`).
    fn full_speed() {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: no preconditions.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: current-process pseudo-handle and the documented struct.
        unsafe {
            SetProcessInformation(
                process,
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }

    unsafe extern "system" fn on_work(_: PTP_CALLBACK_INSTANCE, _: *mut c_void, _: PTP_WORK) {
        see();
    }

    /// What fires one event: `trigger(i)` for a random `i < 64`.
    type Trigger = Box<dyn FnMut(usize)>;

    fn thread_pool() -> Trigger {
        // SAFETY: reserved parameter must be null.
        let pool = unsafe { CreateThreadpool(std::ptr::null()) };
        assert!(pool != 0, "CreateThreadpool");
        let env = TP_CALLBACK_ENVIRON_V3 {
            Version: 3,
            Pool: pool,
            Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
            ..Default::default()
        };
        // SAFETY: static callback, no context; `env` is copied.
        let work =
            unsafe { CreateThreadpoolWork(Some(on_work), std::ptr::null_mut(), &raw const env) };
        assert!(work != 0, "CreateThreadpoolWork");
        // SAFETY: live work object (never closed: the process ends first).
        Box::new(move |_| unsafe { SubmitThreadpoolWork(work) })
    }

    fn condvar() -> Trigger {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let parked = Arc::clone(&pair);
        std::thread::spawn(move || {
            let (flag, cvar) = &*parked;
            let mut set = flag.lock().expect("lock");
            loop {
                while !*set {
                    set = cvar.wait(set).expect("wait");
                }
                *set = false;
                see();
            }
        });
        Box::new(move |_| {
            *pair.0.lock().expect("lock") = true;
            pair.1.notify_one();
        })
    }

    /// Who reads the registered sockets.
    #[derive(PartialEq, Eq)]
    enum Readers {
        /// A spawned task per socket.
        Tasks,
        /// One `rt::run` future on its own thread.
        Blocking,
    }

    fn read(pair: &(rt::Registration, TcpStream), cx: &mut Context<'_>) -> Poll<usize> {
        pair.0
            .poll_io(cx, rt::Interest::READABLE, || (&pair.1).read(&mut [0; 16]))
            .map(|n| n.expect("read"))
    }

    /// 64 registered loopback pairs and their `readers`.
    fn sockets(readers: &Readers) -> Trigger {
        const PAIRS: usize = 64;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let rt = rt::Runtime::new();
        let mut servers = Vec::new();
        let mut regs = Vec::new();
        for _ in 0..PAIRS {
            let client = TcpStream::connect(addr).expect("connect");
            let (server, _) = listener.accept().expect("accept");
            server.set_nodelay(true).expect("nodelay");
            client.set_nonblocking(true).expect("nonblocking");
            let reader = client.try_clone().expect("dup");
            let reg = rt
                .block_on(async {
                    rt::Registration::new(OwnedSocket::from(client), rt::Interest::READABLE)
                })
                .expect("register");
            servers.push(server);
            regs.push(Arc::new((reg, reader)));
        }
        if *readers == Readers::Tasks {
            for pair in regs {
                drop(rt.spawn(async move {
                    loop {
                        if std::future::poll_fn(|cx| read(&pair, cx)).await > 0 {
                            see();
                        }
                    }
                }));
            }
        } else {
            std::thread::spawn(move || {
                rt::run(std::future::poll_fn(|cx| {
                    for pair in &regs {
                        while let Poll::Ready(n) = read(pair, cx) {
                            if n > 0 {
                                see();
                            }
                        }
                    }
                    Poll::<()>::Pending
                }));
            });
        }
        // The runtime lives as long as the process.
        std::mem::forget(rt);
        Box::new(move |i| (&servers[i]).write_all(b"x").expect("write"))
    }

    fn load(threads: usize, secs: u64) {
        let end = Instant::now() + Duration::from_secs(secs);
        let spinners: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::spawn(move || {
                    while Instant::now() < end {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        for t in spinners {
            t.join().expect("spinner");
        }
    }

    #[expect(clippy::print_stdout, reason = "the probe's report")]
    #[expect(clippy::cast_precision_loss, reason = "microseconds for display")]
    pub(super) fn main() {
        full_speed();
        let args: Vec<String> = std::env::args().skip(1).collect();
        let arg =
            |i: usize, default: u64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default);
        let mode = args.first().map_or("task", String::as_str);
        if mode == "load" {
            return load(arg(1, 16) as usize, arg(2, 30));
        }
        let (events, gap) = (arg(1, 2000) as usize, Duration::from_micros(arg(2, 3000)));
        let mut trigger = match mode {
            "task" => sockets(&Readers::Tasks),
            "block" => sockets(&Readers::Blocking),
            "tp" => thread_pool(),
            "condvar" => condvar(),
            other => panic!("unknown mode {other}"),
        };
        std::thread::sleep(Duration::from_millis(50));
        let mut lat = Vec::with_capacity(events);
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..events {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            if gap >= Duration::from_millis(2) {
                std::thread::sleep(gap);
            } else {
                let until = Instant::now() + gap;
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
            SEEN.store(0, Ordering::Release);
            let start = now();
            trigger((rng % 64) as usize);
            let seen = loop {
                match SEEN.load(Ordering::Acquire) {
                    0 => std::hint::spin_loop(),
                    t => break t,
                }
            };
            lat.push(seen.saturating_sub(start));
        }
        lat.sort_unstable();
        let us = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)] as f64 / 1e3;
        let over = |ms: u64| lat.iter().filter(|&&l| l > ms * 1_000_000).count();
        println!(
            "{mode} gap={}us n={events}: p50 {:.1} p90 {:.1} p99 {:.1} p99.9 {:.1} max {:.1} us; >1ms {} >5ms {}",
            gap.as_micros(),
            us(0.5),
            us(0.9),
            us(0.99),
            us(0.999),
            us(1.0),
            over(1),
            over(5),
        );
        let idle = arg(3, 0);
        if idle > 0 {
            println!("pid {}", std::process::id());
            std::thread::sleep(Duration::from_secs(20));
            let start = cpu_100ns();
            std::thread::sleep(Duration::from_secs(idle));
            println!(
                "idle {idle}s after: {:.1} ms CPU",
                cpu_100ns().saturating_sub(start) as f64 / 1e4
            );
        }
    }

    /// User + kernel time this process has used, 100 ns units.
    fn cpu_100ns() -> u64 {
        use windows_sys::Win32::Foundation::FILETIME;
        let (mut created, mut exited, mut kernel, mut user) = Default::default();
        // SAFETY: no preconditions.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: current-process pseudo-handle and four valid out pointers.
        unsafe {
            GetProcessTimes(
                process,
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        };
        let ft = |f: FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
        ft(kernel) + ft(user)
    }
}
