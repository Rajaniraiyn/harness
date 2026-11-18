//! Shared harness for the per-system bench binaries: process probes (CPU, RSS,
//! threads), the `metric value` report protocol, scenario sizes, and the few
//! primitives every system under test shares so only the runtime / client differs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;

/// 13-byte body served at `/small`.
pub const SMALL_BODY: &[u8] = b"hello, world\n";
/// Body length served at `/big`.
pub const BIG_LEN: usize = 10 * 1024 * 1024;
/// Events served at `/sse`.
pub const SSE_EVENTS: usize = 100_000;
/// Payload of one `ws` echo round trip.
pub const WS_MSG: &[u8] = b"0123456789abcdef0123456789abcdef";
/// Concurrent clients in the `conc` scenario.
pub const CONC_CLIENTS: usize = 64;

/// Scenario sizes, scaled by `BENCH_SCALE` (default 1.0) for quick runs.
#[derive(Debug, Clone, Copy)]
pub struct Sizes {
    /// Sequential spawn-then-await.
    pub spawn: usize,
    /// One task spawns this many, then awaits all.
    pub fanout: usize,
    /// Ping-pong round trips.
    pub pingpong: usize,
    /// Concurrent sleeping tasks.
    pub timers: usize,
    /// `spawn_blocking` calls.
    pub blocking: usize,
    /// Sequential small GETs.
    pub seq: usize,
    /// Total small GETs across [`CONC_CLIENTS`].
    pub conc: usize,
    /// 10 MiB downloads.
    pub big: usize,
    /// WebSocket echo round trips ([`WS_MSG`]).
    pub ws: usize,
    /// Small GETs, each on a new connection (`Connection: close`).
    pub handshake: usize,
}

impl Sizes {
    /// Sizes from `BENCH_SCALE`.
    pub fn from_env() -> Self {
        let scale: f64 = std::env::var("BENCH_SCALE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1.0);
        let n = |base: usize| ((base as f64 * scale) as usize).max(1);
        Self {
            spawn: n(200_000),
            fanout: n(1_000_000),
            pingpong: n(1_000_000),
            timers: n(100_000),
            blocking: n(10_000),
            seq: n(10_000),
            conc: n(20_000),
            big: n(10),
            ws: n(20_000),
            handshake: n(1_000),
        }
    }
}

/// Idle window for the `idle` scenario (`BENCH_IDLE_SECS`, default 10).
pub fn idle_window() -> Duration {
    let secs = std::env::var("BENCH_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    Duration::from_secs(secs)
}

/// Child command line: `<scenario> [base-url]`.
#[derive(Debug)]
pub struct Args {
    /// Scenario name, `tls_` prefix stripped: the driver passes the `https://`
    /// base for those and the child runs the same scenario over it.
    pub scenario: String,
    /// Server base URL (net scenarios) or extra argument.
    pub arg: String,
}

impl Args {
    /// Parse `std::env::args`.
    pub fn parse() -> Self {
        let mut it = std::env::args().skip(1);
        let scenario = it.next().unwrap_or_default();
        Self {
            scenario: scenario
                .strip_prefix("tls_")
                .unwrap_or(&scenario)
                .to_owned(),
            arg: it.next().unwrap_or_default(),
        }
    }
}

/// Header pair that forces a new connection per request (`handshake`).
pub const CLOSE: (&str, &str) = ("connection", "close");

/// `cold`: report `main_ms`, the time from `main` (`t0`) to the first body done.
pub fn report_cold(t0: Instant, body_len: usize) {
    assert_eq!(body_len, SMALL_BODY.len(), "short body");
    report("main_ms", t0.elapsed().as_secs_f64() * 1e3);
}

/// Print one metric line of the child → driver protocol.
#[expect(clippy::print_stdout, reason = "the report protocol is stdout")]
pub fn report(name: &str, value: f64) {
    println!("{name} {value}");
}

/// Unknown scenario: exit 2 so the driver marks it unsupported.
pub fn unsupported(scenario: &str) -> ! {
    #[expect(clippy::print_stderr, reason = "diagnostic for the driver")]
    {
        eprintln!("unsupported scenario {scenario:?}");
    }
    std::process::exit(2)
}

/// Wall + process CPU at the start of a measured section.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    wall: Instant,
    cpu: Duration,
    cycles: Option<u64>,
}

impl Probe {
    /// Start measuring.
    pub fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: sys::cpu_time(),
            cycles: sys::cycles(),
        }
    }

    /// Wall time since [`Probe::start`].
    pub fn elapsed(&self) -> Duration {
        self.wall.elapsed()
    }

    /// Report `wall_ms`, `cpu_ms`, `ops_s`, `cpu_ns_op`, plus RSS / peak / threads.
    pub fn finish(self, ops: usize) {
        let wall = self.wall.elapsed();
        let cpu = sys::cpu_time().saturating_sub(self.cpu);
        report("wall_ms", wall.as_secs_f64() * 1e3);
        report("cpu_ms", cpu.as_secs_f64() * 1e3);
        if ops > 0 {
            report("ops_s", ops as f64 / wall.as_secs_f64());
            report("cpu_ns_op", cpu.as_nanos() as f64 / ops as f64);
            if let (Some(a), Some(b)) = (self.cycles, sys::cycles()) {
                report("cycles_op", b.saturating_sub(a) as f64 / ops as f64);
            }
        }
        memory();
    }
}

/// Report current RSS, peak RSS and thread count.
pub fn memory() {
    report("rss_kb", (sys::rss() / 1024) as f64);
    report("peak_rss_kb", (sys::peak_rss() / 1024) as f64);
    report("threads", f64::from(sys::threads()));
}

/// Report `p50_<unit>` / `p99_<unit>` of `samples` (sorted in place).
pub fn percentiles(name: &str, samples: &mut [u64]) {
    if samples.is_empty() {
        return;
    }
    samples.sort_unstable();
    let at = |p: f64| samples[((samples.len() - 1) as f64 * p) as usize] as f64;
    report(&format!("p50_{name}"), at(0.50));
    report(&format!("p99_{name}"), at(0.99));
}

/// Nanoseconds since `t`, saturating.
pub fn ns_since(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Timer duration for task `i`: 1–10 ms, deterministic.
pub fn timer_duration(i: usize) -> Duration {
    Duration::from_millis(1 + (i % 10) as u64)
}

/// Deterministic CPU-bound work the optimizer cannot remove.
pub fn cpu_work(iters: u64) -> u64 {
    let mut x = std::hint::black_box(0x9E37_79B9_7F4A_7C15_u64);
    for _ in 0..iters {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    x
}

/// `cpu_work` iterations for one chunk (~5 ms on a modern core).
pub const CPU_CHUNK_ITERS: u64 = 5_000_000;

/// Chunks for the `cpu` scenario: 4 per core.
pub fn cpu_chunks() -> usize {
    4 * cores()
}

/// Available parallelism.
pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
}

/// Time one chunk serially (best of 3) — the single-core baseline for `speedup`.
pub fn cpu_serial_chunk() -> Duration {
    (0..3)
        .map(|_| {
            let t = Instant::now();
            std::hint::black_box(cpu_work(CPU_CHUNK_ITERS));
            t.elapsed()
        })
        .min()
        .unwrap_or_default()
}

/// Report `speedup` (serial-equivalent time / wall) and `cores`.
pub fn report_speedup(serial_chunk: Duration, chunks: usize, wall: Duration) {
    report(
        "speedup",
        serial_chunk.as_secs_f64() * chunks as f64 / wall.as_secs_f64(),
    );
    report("cores", cores() as f64);
}

/// Runtime-agnostic one-way wake signal: the ping-pong primitive.
#[derive(Debug, Default)]
pub struct Signal {
    set: AtomicBool,
    waker: AtomicWaker,
}

impl Signal {
    /// Set and wake the waiter.
    pub fn notify(&self) {
        self.set.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Wait until set, then clear.
    pub async fn wait(&self) {
        std::future::poll_fn(|cx| {
            if self.set.swap(false, Ordering::Acquire) {
                return Poll::Ready(());
            }
            self.waker.register(cx.waker());
            if self.set.swap(false, Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Minimal SSE parser shared by the baselines, field-for-field with net's:
/// LF / CRLF lines, `:` comments, one optional space after `field:`, `data`
/// lines joined with `\n`, `event` reset and `id` kept across dispatches; a
/// blank line dispatches when data is non-empty. Buffers are reused.
#[derive(Debug, Default)]
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<u8>,
    event: Vec<u8>,
    id: Vec<u8>,
    /// Events dispatched.
    pub events: usize,
}

impl SseParser {
    /// Feed one body chunk, dispatching every complete event.
    pub fn feed(&mut self, mut chunk: &[u8]) {
        while let Some(i) = memchr::memchr(b'\n', chunk) {
            if self.line.is_empty() {
                self.on_line(&chunk[..i]);
            } else {
                let mut line = std::mem::take(&mut self.line);
                line.extend_from_slice(&chunk[..i]);
                self.on_line(&line);
                line.clear();
                self.line = line;
            }
            chunk = &chunk[i + 1..];
        }
        self.line.extend_from_slice(chunk);
    }

    fn on_line(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            if !self.data.is_empty() {
                self.data.pop(); // the last data line's `\n`
                std::hint::black_box((&self.event, &self.id, &self.data));
                self.events += 1;
            }
            self.data.clear();
            self.event.clear();
            return;
        }
        let (field, value) = match memchr::memchr(b':', line) {
            Some(0) => return,
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &[][..]),
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"data" => {
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            b"event" => value.clone_into(&mut self.event),
            b"id" if !value.contains(&0) => value.clone_into(&mut self.id),
            _ => {}
        }
    }
}

/// Process probes per OS.
pub mod sys {
    use std::time::Duration;

    #[cfg(windows)]
    mod imp {
        use std::time::Duration;

        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, GetProcessTimes,
        };
        use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;

        fn ft(t: FILETIME) -> u64 {
            (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
        }

        pub(super) fn cpu_time() -> Duration {
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
            // SAFETY: pseudo-handle of this process; out-pointers are valid locals.
            unsafe {
                GetProcessTimes(
                    GetCurrentProcess(),
                    &raw mut c,
                    &raw mut e,
                    &raw mut k,
                    &raw mut u,
                )
            };
            Duration::from_nanos((ft(k) + ft(u)) * 100)
        }

        pub(super) fn cycles() -> Option<u64> {
            let mut c = 0;
            // SAFETY: pseudo-handle of this process; `c` is a valid out-pointer.
            (unsafe { QueryProcessCycleTime(GetCurrentProcess(), &raw mut c) } != 0).then_some(c)
        }

        fn mem() -> PROCESS_MEMORY_COUNTERS {
            // SAFETY: plain-data struct; all-zero is valid.
            let mut m: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
            m.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            // SAFETY: pseudo-handle of this process; `m` is a valid out-pointer of size `cb`.
            unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut m, m.cb) };
            m
        }

        pub(super) fn rss() -> u64 {
            mem().WorkingSetSize as u64
        }

        pub(super) fn peak_rss() -> u64 {
            mem().PeakWorkingSetSize as u64
        }

        pub(super) fn threads() -> u32 {
            // SAFETY: snapshot of all processes; closed below.
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snap == INVALID_HANDLE_VALUE {
                return 0;
            }
            // SAFETY: plain-data struct; all-zero is valid.
            let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            // SAFETY: trivially safe query.
            let me = unsafe { GetCurrentProcessId() };
            let mut n = 0;
            // SAFETY: `snap` is a live snapshot; `e` is a valid out-pointer with `dwSize` set.
            let mut ok = unsafe { Process32FirstW(snap, &raw mut e) } != 0;
            while ok {
                if e.th32ProcessID == me {
                    n = e.cntThreads;
                    break;
                }
                // SAFETY: as above.
                ok = unsafe { Process32NextW(snap, &raw mut e) } != 0;
            }
            // SAFETY: `snap` is owned here and not used afterwards.
            unsafe { CloseHandle(snap) };
            n
        }
    }

    #[cfg(unix)]
    mod imp {
        use std::time::Duration;

        fn rusage() -> libc::rusage {
            // SAFETY: plain-data struct; all-zero is valid.
            let mut r: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: `r` is a valid out-pointer.
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut r) };
            r
        }

        fn tv(t: libc::timeval) -> Duration {
            Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000)
        }

        pub(super) fn cpu_time() -> Duration {
            let r = rusage();
            tv(r.ru_utime) + tv(r.ru_stime)
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn status(key: &str) -> u64 {
            let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            s.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next()?.parse().ok())
                .unwrap_or(0)
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub(super) fn rss() -> u64 {
            status("VmRSS:") * 1024
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub(super) fn peak_rss() -> u64 {
            status("VmHWM:") * 1024
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        pub(super) fn threads() -> u32 {
            status("Threads:") as u32
        }

        #[cfg(target_vendor = "apple")]
        fn task_info() -> libc::proc_taskinfo {
            // SAFETY: plain-data struct; all-zero is valid.
            let mut t: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
            let size =
                libc::c_int::try_from(size_of::<libc::proc_taskinfo>()).expect("small struct");
            // SAFETY: own pid; `t` is a valid out-buffer of `size` bytes.
            unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDTASKINFO,
                    0,
                    (&raw mut t).cast(),
                    size,
                )
            };
            t
        }

        #[cfg(target_vendor = "apple")]
        pub(super) fn rss() -> u64 {
            task_info().pti_resident_size
        }

        #[cfg(target_vendor = "apple")]
        pub(super) fn peak_rss() -> u64 {
            rusage().ru_maxrss as u64 // bytes on Apple
        }

        #[cfg(target_vendor = "apple")]
        pub(super) fn threads() -> u32 {
            task_info().pti_threadnum as u32
        }
    }

    /// CPU cycles charged to this process (Windows: exact, unlike the 15.6 ms
    /// `GetProcessTimes` tick). `None` where the OS has no such counter.
    pub fn cycles() -> Option<u64> {
        #[cfg(windows)]
        return imp::cycles();
        #[cfg(not(windows))]
        None
    }

    /// User + kernel CPU time of this process.
    pub fn cpu_time() -> Duration {
        imp::cpu_time()
    }

    /// Resident set / working set, bytes.
    pub fn rss() -> u64 {
        imp::rss()
    }

    /// Peak resident set, bytes.
    pub fn peak_rss() -> u64 {
        imp::peak_rss()
    }

    /// OS threads in this process.
    pub fn threads() -> u32 {
        imp::threads()
    }
}

/// Runtime scenarios written once against [`Exec`]; each runtime binary only adapts.
pub mod runtime {
    use std::future::Future;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::{Probe, Signal, Sizes, memory, ns_since, percentiles, report, sys};

    /// The surface every runtime under test adapts to.
    pub trait Exec: 'static {
        /// Awaitable task output (panics propagate).
        type Join<T: Send + 'static>: Future<Output = T> + Send + 'static;
        /// Spawn onto the current runtime.
        fn spawn<F>(f: F) -> Self::Join<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static;
        /// Run `f` on the blocking pool.
        fn spawn_blocking<F, R>(f: F) -> Self::Join<R>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static;
        /// Timer.
        fn sleep(d: Duration) -> impl Future<Output = ()> + Send;
        /// Drive `f` on this thread.
        fn block_on<F: Future>(&self, f: F) -> F::Output;
    }

    /// Scenarios this module knows.
    pub const SCENARIOS: &[&str] = &[
        "spawn", "fanout", "pingpong", "timers", "blocking", "cpu", "idle", "noop",
    ];

    /// Run `scenario` on the runtime built by `make`.
    pub fn run<E: Exec>(scenario: &str, make: impl FnOnce() -> E) {
        let sizes = Sizes::from_env();
        let before = sys::rss();
        let rt = make();
        match scenario {
            "noop" => rt.block_on(async {}),
            "idle" => {
                report(
                    "rss_create_kb",
                    (sys::rss().saturating_sub(before) / 1024) as f64,
                );
                // Wake the workers once, then let the runtime sit idle.
                rt.block_on(async {
                    E::spawn(async {}).await;
                    E::spawn_blocking(|| ()).await;
                });
                let p = Probe::start();
                rt.block_on(async { E::sleep(crate::idle_window()).await });
                report(
                    "idle_cpu_ms",
                    sys::cpu_time().saturating_sub(p.cpu).as_secs_f64() * 1e3,
                );
                if let (Some(a), Some(b)) = (p.cycles, sys::cycles()) {
                    report("idle_mcycles", b.saturating_sub(a) as f64 / 1e6);
                }
                memory();
            }
            "spawn" => warm(&rt, sizes.spawn, "join_ns", |n| async move {
                E::spawn(spawn_seq::<E>(n)).await
            }),
            "fanout" => warm(&rt, sizes.fanout, "", |n| async move {
                E::spawn(fanout::<E>(n)).await
            }),
            "pingpong" => warm(&rt, sizes.pingpong, "rtt_ns", pingpong::<E>),
            "timers" => warm(&rt, sizes.timers, "late_us", timers::<E>),
            "blocking" => warm(&rt, sizes.blocking, "", blocking::<E>),
            "cpu" => {
                let serial = crate::cpu_serial_chunk();
                let chunks = crate::cpu_chunks();
                rt.block_on(cpu::<E>(crate::cores()));
                let p = Probe::start();
                rt.block_on(cpu::<E>(chunks));
                crate::report_speedup(serial, chunks, p.wall.elapsed());
                p.finish(chunks);
            }
            other => crate::unsupported(other),
        }
    }

    /// Warm up at a tenth of `n`, measure `n`, then report the scenario's samples as `name`.
    fn warm<E: Exec, F: Future<Output = Vec<u64>>>(
        rt: &E,
        n: usize,
        name: &str,
        f: impl Fn(usize) -> F,
    ) {
        rt.block_on(f((n / 10).max(1)));
        let p = Probe::start();
        let mut samples = rt.block_on(f(n));
        p.finish(n);
        percentiles(name, &mut samples);
    }

    /// Spawn one, await it, repeat (spawn→complete→join latency).
    async fn spawn_seq<E: Exec>(n: usize) -> Vec<u64> {
        let mut lat = Vec::with_capacity(n);
        for i in 0..n {
            let t = Instant::now();
            black_box(E::spawn(async move { black_box(i) }).await);
            lat.push(ns_since(t));
        }
        lat
    }

    /// One task spawns `n`, then awaits all.
    async fn fanout<E: Exec>(n: usize) -> Vec<u64> {
        let joins: Vec<_> = (0..n)
            .map(|i| E::spawn(async move { black_box(i) }))
            .collect();
        let mut sum = 0;
        for j in joins {
            sum += j.await;
        }
        black_box(sum);
        Vec::new()
    }

    /// Two tasks alternate wakes; reports round-trip (two wakes) latency.
    async fn pingpong<E: Exec>(n: usize) -> Vec<u64> {
        let (there, back) = (Arc::new(Signal::default()), Arc::new(Signal::default()));
        let echo = E::spawn({
            let (there, back) = (Arc::clone(&there), Arc::clone(&back));
            async move {
                for _ in 0..n {
                    there.wait().await;
                    back.notify();
                }
            }
        });
        let driver = E::spawn(async move {
            let mut lat = Vec::with_capacity(n);
            for _ in 0..n {
                let t = Instant::now();
                there.notify();
                back.wait().await;
                lat.push(ns_since(t));
            }
            lat
        });
        let lat = driver.await;
        echo.await;
        lat
    }

    /// `n` mostly-idle tasks each woken once by a 1–10 ms timer; reports lateness.
    async fn timers<E: Exec>(n: usize) -> Vec<u64> {
        let joins: Vec<_> = (0..n)
            .map(|i| {
                E::spawn(async move {
                    let d = crate::timer_duration(i);
                    let t = Instant::now();
                    E::sleep(d).await;
                    ns_since(t).saturating_sub(d.as_nanos() as u64) / 1000
                })
            })
            .collect();
        let mut late = Vec::with_capacity(n);
        for j in joins {
            late.push(j.await);
        }
        late
    }

    /// `n` tiny `spawn_blocking` calls in flight at once.
    async fn blocking<E: Exec>(n: usize) -> Vec<u64> {
        let joins: Vec<_> = (0..n)
            .map(|i| E::spawn_blocking(move || black_box(i)))
            .collect();
        for j in joins {
            black_box(j.await);
        }
        Vec::new()
    }

    /// CPU-bound chunks as async tasks: do all cores get used?
    async fn cpu<E: Exec>(chunks: usize) {
        let joins: Vec<_> = (0..chunks)
            .map(|_| E::spawn(async { crate::cpu_work(crate::CPU_CHUNK_ITERS) }))
            .collect();
        for j in joins {
            black_box(j.await);
        }
    }
}
