//! Wake latency probe (Windows): how long a wake takes to reach the code it
//! wakes, one event at a time, as a histogram.
//!
//! `wake_latency <mode> [events] [gap_us] [idle_s]`, an event every `gap_us`
//! (slept from 2 ms up, spun below); with `idle_s`, it then sits idle for
//! 20 s (spare threads time out) and reports the process's CPU time over
//! the next `idle_s` seconds and its pid (for an outside thread count):
//! - `task`: write → read through readiness. 64 loopback TCP pairs, each
//!   client registered readable with `rt` and read by a spawned task; one
//!   byte goes to a random pair, timed from just before the write to the
//!   task's read.
//! - `block`: the same, but one `rt::run` future on its own thread reads all
//!   pairs (no lane involved).
//! - `tp`: submit → callback of a bare private Thread Pool work object.
//! - `condvar`: notify → wake of a thread parked on a `Condvar` (how the
//!   Linux lane threads park).
//! - `wait`: `SetEvent` → poll of a task waiting on an auto-reset event
//!   through `rt::windows::HandleWait` (how console input wakes).
//! - `load <threads> <secs>`: spin `threads` threads, to run beside another
//!   instance (other processes keeping every core busy).
//!
//! Sampling starts once every reader is armed (waiting for its first
//! event), and the first event is reported apart from the histogram (it
//! includes the cold start of the waking path). An event not seen within
//! 5 s ends the run with the mode and event that stalled.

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
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
    /// Readers waiting for their first event.
    static ARMED: AtomicUsize = AtomicUsize::new(0);
    /// Longest wait for one event before the run is declared stalled.
    const STALL: Duration = Duration::from_secs(5);
    const PAIRS: usize = 64;

    fn see() {
        SEEN.store(now(), Ordering::Release);
    }

    /// Full speed however the probe was launched (a windowless shell gets
    /// `EcoQoS`); whether the override took.
    fn full_speed() -> bool {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: no preconditions.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: current-process pseudo-handle and the documented struct.
        let set = unsafe {
            SetProcessInformation(
                process,
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        set != 0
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

    fn event_wait() -> Trigger {
        use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};
        // SAFETY: an unnamed auto-reset event, never closed (the process ends first).
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null(), "CreateEventW");
        // SAFETY: open for the life of the process (above).
        let handle = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(event) };
        let wait = rt::windows::HandleWait::new(handle).expect("HandleWait");
        let rt = rt::Runtime::new();
        drop(rt.spawn(async move {
            let mut armed = false;
            loop {
                std::future::poll_fn(|cx| {
                    let r = wait.poll_signaled(cx);
                    if r.is_pending() && !std::mem::replace(&mut armed, true) {
                        ARMED.fetch_add(1, Ordering::Release);
                    }
                    r
                })
                .await;
                see();
            }
        }));
        std::mem::forget(rt);
        let event = event as usize;
        // SAFETY: the live event above.
        Box::new(move |_| unsafe {
            SetEvent(event as windows_sys::Win32::Foundation::HANDLE);
        })
    }

    fn condvar() -> Trigger {
        let pair = Arc::new((Mutex::new(false), Condvar::new()));
        let parked = Arc::clone(&pair);
        std::thread::spawn(move || {
            let (flag, cvar) = &*parked;
            let mut set = flag.lock().expect("lock");
            // Under the lock: a notify after this finds the flag.
            ARMED.fetch_add(1, Ordering::Release);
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

    /// Read what is there; `Ready(false)` at EOF (the writer is gone).
    fn read(pair: &(rt::Registration, TcpStream), cx: &mut Context<'_>) -> Poll<bool> {
        pair.0
            .poll_io(cx, rt::Interest::READABLE, || (&pair.1).read(&mut [0; 16]))
            .map(|n| n.expect("read") > 0)
    }

    /// `PAIRS` registered loopback pairs and their `readers`.
    fn sockets(readers: &Readers) -> Trigger {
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
                    let mut armed = false;
                    loop {
                        let open = std::future::poll_fn(|cx| {
                            let r = read(&pair, cx);
                            if r.is_pending() && !std::mem::replace(&mut armed, true) {
                                ARMED.fetch_add(1, Ordering::Release);
                            }
                            r
                        })
                        .await;
                        if !open {
                            return;
                        }
                        see();
                    }
                }));
            }
        } else {
            std::thread::spawn(move || {
                let mut armed = false;
                rt::run(std::future::poll_fn(|cx| {
                    for pair in &regs {
                        while let Poll::Ready(open) = read(pair, cx) {
                            if !open {
                                return Poll::Ready(());
                            }
                            see();
                        }
                    }
                    if !std::mem::replace(&mut armed, true) {
                        ARMED.fetch_add(PAIRS, Ordering::Release);
                    }
                    Poll::Pending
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

    /// Wait until `ready()`, at most [`STALL`]; `false` if it never was.
    fn wait_for(ready: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while !ready() {
            if start.elapsed() > STALL {
                return false;
            }
            std::hint::spin_loop();
        }
        true
    }

    #[expect(clippy::print_stdout, reason = "the probe's report")]
    #[expect(clippy::cast_precision_loss, reason = "microseconds for display")]
    pub(super) fn main() {
        let unthrottled = full_speed();
        let args: Vec<String> = std::env::args().skip(1).collect();
        let arg =
            |i: usize, default: u64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(default);
        let mode = args.first().map_or("task", String::as_str);
        if mode == "load" {
            return load(arg(1, 16) as usize, arg(2, 30));
        }
        let (events, gap) = (arg(1, 2000) as usize, Duration::from_micros(arg(2, 3000)));
        assert!(events > 0, "at least one event");
        let (mut trigger, readers) = match mode {
            "task" => (sockets(&Readers::Tasks), PAIRS),
            "block" => (sockets(&Readers::Blocking), PAIRS),
            "tp" => (thread_pool(), 0),
            "condvar" => (condvar(), 1),
            "wait" => (event_wait(), 1),
            other => panic!("unknown mode {other}"),
        };
        if !wait_for(|| ARMED.load(Ordering::Acquire) >= readers) {
            println!(
                "{mode}: only {} of {readers} readers armed",
                ARMED.load(Ordering::Acquire)
            );
            std::process::exit(1);
        }
        if !unthrottled {
            println!("{mode}: power throttling could not be turned off (EcoQoS may apply)");
        }
        let mut lat = Vec::with_capacity(events);
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        for event in 0..events {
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
            let target = (rng % PAIRS as u64) as usize;
            let start = now();
            trigger(target);
            if !wait_for(|| SEEN.load(Ordering::Acquire) != 0) {
                println!("{mode}: event {event} (pair {target}) not seen within {STALL:?}");
                std::process::exit(1);
            }
            lat.push(SEEN.load(Ordering::Acquire).saturating_sub(start));
        }
        let first = lat.remove(0);
        if lat.is_empty() {
            lat.push(first);
        }
        lat.sort_unstable();
        let us = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)] as f64 / 1e3;
        let over = |ms: u64| lat.iter().filter(|&&l| l > ms * 1_000_000).count();
        println!(
            "{mode} gap={}us n={events}: first {:.1}; p50 {:.1} p90 {:.1} p99 {:.1} p99.9 {:.1} max {:.1} us; >1ms {} >5ms {}",
            gap.as_micros(),
            first as f64 / 1e3,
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
