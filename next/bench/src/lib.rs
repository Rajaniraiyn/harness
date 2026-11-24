//! Shared process probes, scenario sizes and the `metric value` output
//! protocol for benchmark binaries.

use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;

pub mod agent;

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
/// Idle gap between two `burst` rounds of [`CONC_CLIENTS`] GETs: long enough for
/// delayed-ACK and pool timers to fire and worker threads to park, short of any
/// keep-alive / idle timeout.
pub const BURST_GAP: Duration = Duration::from_millis(50);
/// Body length of one `up1m` POST (`up10m` posts [`BIG_LEN`]).
pub const UP_SMALL_LEN: usize = 1024 * 1024;

/// The first `len` bytes of the upload body (`len` <= [`BIG_LEN`]), allocated once.
pub fn upload_body(len: usize) -> &'static [u8] {
    static B: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    &B.get_or_init(|| vec![b'u'; BIG_LEN])[..len]
}

/// The `up*` body length and request count of a scenario.
fn upload(scenario: &str, sizes: &Sizes) -> (usize, usize) {
    if scenario == "up10m" {
        (BIG_LEN, sizes.up_big)
    } else {
        (UP_SMALL_LEN, sizes.up_small)
    }
}

/// Runtime-agnostic sleep: a helper thread sets a [`Signal`] after `d` (the
/// `burst` gaps; spawning it costs every client the same).
pub async fn sleep(d: Duration) {
    let s = std::sync::Arc::new(Signal::default());
    let t = std::sync::Arc::clone(&s);
    std::thread::spawn(move || {
        std::thread::sleep(d);
        t.notify();
    });
    s.wait().await;
}

/// Scenario sizes, scaled by the driver (default 1.0) for quick runs.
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
    /// `burst` rounds of [`CONC_CLIENTS`] concurrent GETs, [`BURST_GAP`] apart.
    pub burst: usize,
    /// `up1m` POSTs of [`UP_SMALL_LEN`].
    pub up_small: usize,
    /// `up10m` POSTs of [`BIG_LEN`].
    pub up_big: usize,
}

impl Sizes {
    /// Sizes at the workload scale supplied by the driver.
    pub fn from_args() -> Self {
        let factor = child_arg(4, 1.0);
        let n = |base| scale(base, factor);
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
            handshake: n(200),
            burst: n(40),
            up_small: n(50),
            up_big: n(10),
        }
    }
}

/// Scale an operation count, keeping the smallest workload executable.
pub fn scale(count: usize, factor: f64) -> usize {
    ((count as f64 * factor) as usize).max(1)
}

/// Read a positional setting sent by the driver.
pub fn child_arg<T: std::str::FromStr>(index: usize, default: T) -> T {
    std::env::args()
        .nth(index)
        .and_then(|arg| arg.parse().ok())
        .unwrap_or(default)
}

/// Idle window for the runtime benchmark.
pub fn idle_window() -> Duration {
    Duration::from_secs(child_arg(5, 10))
}

/// Child command line: `<scenario> [base-url] [flavor]`.
#[derive(Debug)]
pub struct Args {
    /// Scenario name, `tls_` prefix stripped: the driver passes the `https://`
    /// base for those and the child runs the same scenario over it.
    pub scenario: String,
    /// Server base URL (net / ws scenarios); empty for rt.
    pub arg: String,
    /// Variant of the system under test (`ct`, `fresh`, ...); empty = default.
    pub flavor: String,
}

/// Every system runs at full speed regardless of how the bench was launched:
/// Windows applies EcoQoS (E-cores, low clock — ~10x slower on hybrid CPUs)
/// to processes started from a background or windowless shell. Opt the
/// process out of execution-speed throttling; per-thread QoS chosen by the
/// system under test (e.g. `rt` background runtimes) still applies.
pub fn foreground_speed() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
            ProcessPowerThrottling, SetProcessInformation,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // SAFETY: current-process pseudo-handle and the documented struct.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
        fastest_cores();
    }
}

/// On a hybrid CPU, keep the process on its fastest core class. Which class the OS
/// puts a process's threads on sticks for the life of the process, so without this the
/// per-op cost of one runtime splits into two clusters between runs (measured on a
/// 6P + 4E laptop: rt `fanout` 860 or 1,090 cycles/op), and a paired comparison
/// resolves nothing smaller than that gap.
#[cfg(windows)]
fn fastest_cores() {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemCpuSetInformation(
            info: *mut u8,
            len: u32,
            ret: *mut u32,
            process: isize,
            flags: u32,
        ) -> i32;
        fn SetProcessDefaultCpuSets(process: isize, ids: *const u32, count: u32) -> i32;
    }
    let mut buf = vec![0u8; 64 << 10];
    let mut len = 0;
    // SAFETY: `buf` is writable for its length; no process filter (0).
    let ok = unsafe {
        GetSystemCpuSetInformation(buf.as_mut_ptr(), buf.len() as u32, &raw mut len, 0, 0)
    };
    if ok == 0 {
        return;
    }
    // `SYSTEM_CPU_SET_INFORMATION`: Size u32 @0, Id u32 @8, EfficiencyClass u8 @18.
    let mut sets = Vec::new();
    let mut at = 0;
    while at + 19 <= len as usize {
        let size = u32::from_le_bytes(buf[at..at + 4].try_into().expect("4 bytes")) as usize;
        let id = u32::from_le_bytes(buf[at + 8..at + 12].try_into().expect("4 bytes"));
        sets.push((id, buf[at + 18]));
        at += size.max(1);
    }
    let Some(fastest) = sets.iter().map(|s| s.1).max() else {
        return;
    };
    let ids: Vec<u32> = sets
        .iter()
        .filter(|s| s.1 == fastest)
        .map(|s| s.0)
        .collect();
    if ids.len() == sets.len() {
        return;
    }
    // SAFETY: current-process pseudo-handle; `ids` are CPU set ids the OS just listed.
    unsafe {
        SetProcessDefaultCpuSets(GetCurrentProcess() as isize, ids.as_ptr(), ids.len() as u32)
    };
}

impl Args {
    /// Parse `std::env::args`.
    pub fn parse() -> Self {
        foreground_speed();
        let mut it = std::env::args().skip(1);
        let scenario = it.next().unwrap_or_default();
        Self {
            scenario: scenario
                .strip_prefix("tls_")
                .unwrap_or(&scenario)
                .to_owned(),
            arg: it.next().unwrap_or_default(),
            flavor: it.next().unwrap_or_default(),
        }
    }
}

/// An extra request header (name, value).
pub type Header = (&'static str, &'static str);

/// Header pair that forces a new connection per request (`handshake`).
pub const CLOSE: Header = ("connection", "close");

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
    cswitches: Option<u64>,
    system: Option<u64>,
}

impl Probe {
    /// Start measuring.
    pub fn start() -> Self {
        let cswitches = sys::cswitches();
        let system = sys::system_cycles();
        Self {
            system,
            wall: Instant::now(),
            cpu: sys::cpu_time(),
            cycles: sys::cycles(),
            cswitches,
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
            if let (Some(a), Some(b)) = (self.cswitches, sys::cswitches()) {
                report("cswitch_op", b.saturating_sub(a) as f64 / ops as f64);
            }
            if let (Some(a), Some(b)) = (self.system, sys::system_cycles()) {
                report("kcycles_op", b.saturating_sub(a) as f64 / ops as f64);
            }
        }
        memory();
    }
}

/// Report current RSS, peak RSS, private RSS (where the OS has it) and thread count.
pub fn memory() {
    report("rss_kb", (sys::rss() / 1024) as f64);
    report("peak_rss_kb", (sys::peak_rss() / 1024) as f64);
    if let Some(private) = sys::private_rss() {
        report("private_kb", (private / 1024) as f64);
    }
    #[cfg(windows)]
    report("peak_commit_kb", (sys::peak_commit() / 1024) as f64);
    report("threads", f64::from(sys::threads()));
}

/// After a concurrency burst: `settled_private_kb`, the private bytes once the process
/// has been quiet for [`SETTLE`]. `private_kb` is read the moment the burst ends, before
/// the heap decommits what it freed (measured on Windows with the segment heap: `net`
/// on WinHTTP at 64-way concurrency drops from ~70 MB to ~9 MB 0.5-0.75 s later).
pub fn settled_memory() {
    std::thread::sleep(SETTLE);
    if let Some(private) = sys::private_rss() {
        report("settled_private_kb", (private / 1024) as f64);
    }
}

/// How long [`settled_memory`] waits.
pub const SETTLE: Duration = Duration::from_secs(2);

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
    pub fn feed(&mut self, chunk: &[u8]) {
        self.feed_with(chunk, |_| {});
    }

    /// [`Self::feed`], handing each dispatched event's `data` to `on_data`.
    pub fn feed_with(&mut self, mut chunk: &[u8], mut on_data: impl FnMut(&[u8])) {
        while let Some(i) = memchr::memchr(b'\n', chunk) {
            if self.line.is_empty() {
                self.on_line(&chunk[..i], &mut on_data);
            } else {
                let mut line = std::mem::take(&mut self.line);
                line.extend_from_slice(&chunk[..i]);
                self.on_line(&line, &mut on_data);
                line.clear();
                self.line = line;
            }
            chunk = &chunk[i + 1..];
        }
        self.line.extend_from_slice(chunk);
    }

    fn on_line(&mut self, line: &[u8], on_data: &mut impl FnMut(&[u8])) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            if !self.data.is_empty() {
                self.data.pop(); // the last data line's `\n`
                std::hint::black_box((&self.event, &self.id, &self.data));
                on_data(&self.data);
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

        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, GetProcessTimes,
        };
        use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;

        fn ft(t: FILETIME) -> u64 {
            (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
        }

        pub(super) fn cpu_time() -> Duration {
            // SAFETY: returns this process's pseudo-handle; no preconditions.
            cpu_of(unsafe { GetCurrentProcess() })
        }

        /// User + kernel CPU of the process behind `h` (live or exited, handle still open).
        pub(crate) fn cpu_of(process: HANDLE) -> Duration {
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
            // SAFETY: `process` is an open process handle; out-pointers are valid locals.
            unsafe { GetProcessTimes(process, &raw mut c, &raw mut e, &raw mut k, &raw mut u) };
            Duration::from_nanos((ft(k) + ft(u)) * 100)
        }

        pub(super) fn cycles() -> Option<u64> {
            let mut c = 0;
            // SAFETY: pseudo-handle of this process; `c` is a valid out-pointer.
            (unsafe { QueryProcessCycleTime(GetCurrentProcess(), &raw mut c) } != 0).then_some(c)
        }

        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
        }

        /// One `SystemProcessInformation` snapshot (every process, x64 layout as in
        /// the driver's `procinfo`).
        fn snapshot() -> Option<Vec<u8>> {
            const STATUS_INFO_LENGTH_MISMATCH: i32 =
                i32::from_ne_bytes(0xC000_0004_u32.to_ne_bytes());
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let mut ret = 0;
                // SAFETY: `buf` is a valid writable buffer of the given length.
                let st = unsafe {
                    NtQuerySystemInformation(5, buf.as_mut_ptr(), buf.len() as u32, &raw mut ret)
                };
                if st == STATUS_INFO_LENGTH_MISMATCH {
                    let len = (ret as usize).max(buf.len()) * 2;
                    buf.resize(len, 0);
                    continue;
                }
                return (st >= 0).then_some(buf);
            }
        }

        fn u32_at(b: &[u8], o: usize) -> u64 {
            b.get(o..o + 4).map_or(0, |v| {
                u64::from(u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
            })
        }

        /// The snapshot entry of process `pid`.
        fn entry(buf: &[u8], pid: u64) -> Option<&[u8]> {
            let mut off = 0;
            loop {
                let p = buf.get(off..)?;
                if u64::from_le_bytes(p.get(80..88)?.try_into().ok()?) == pid {
                    return Some(p);
                }
                match u32_at(p, 0) {
                    0 => return None,
                    next => off += next as usize,
                }
            }
        }

        /// Context switches of this process's live threads (threads that exited
        /// are not counted).
        pub(super) fn cswitches() -> Option<u64> {
            let buf = snapshot()?;
            // SAFETY: trivially safe query.
            let p = entry(&buf, u64::from(unsafe { GetCurrentProcessId() }))?;
            Some(
                (0..u32_at(p, 4) as usize)
                    .map(|t| u32_at(p, 256 + t * 80 + 64))
                    .sum(),
            )
        }

        /// CPU cycles of the System process (PID 4): kernel work done on no
        /// process's behalf, e.g. http.sys / msquic.sys serving WinHTTP's HTTP/3.
        pub(super) fn system_cycles() -> Option<u64> {
            let buf = snapshot()?;
            let p = entry(&buf, 4)?;
            Some(u64::from_le_bytes(p.get(24..32)?.try_into().ok()?))
        }

        fn mem() -> PROCESS_MEMORY_COUNTERS {
            // SAFETY: returns this process's pseudo-handle; no preconditions.
            mem_of(unsafe { GetCurrentProcess() })
        }

        pub(crate) fn mem_of(h: HANDLE) -> PROCESS_MEMORY_COUNTERS {
            // SAFETY: plain-data struct; all-zero is valid.
            let mut m: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
            m.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            // SAFETY: `h` is an open process handle; `m` is a valid out-pointer of size `cb`.
            unsafe { K32GetProcessMemoryInfo(h, &raw mut m, m.cb) };
            m
        }

        pub(super) fn rss() -> u64 {
            mem().WorkingSetSize as u64
        }

        pub(super) fn peak_rss() -> u64 {
            mem().PeakWorkingSetSize as u64
        }

        pub(super) fn peak_commit() -> u64 {
            mem().PeakPagefileUsage as u64
        }

        /// Private working set (Task Manager's "Memory"): RSS minus shared
        /// image / mapped pages. `None` before Windows 10 1809.
        pub(super) fn private_rss() -> Option<u64> {
            // SAFETY: plain-data struct; all-zero is valid.
            let mut m: PROCESS_MEMORY_COUNTERS_EX2 = unsafe { std::mem::zeroed() };
            m.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
            // SAFETY: this process's pseudo-handle; `m` is a valid out-pointer of size `cb`.
            let ok =
                unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut m).cast(), m.cb) };
            (ok != 0 && m.PrivateWorkingSetSize != 0).then_some(m.PrivateWorkingSetSize as u64)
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

        #[expect(
            clippy::unnecessary_wraps,
            reason = "the shared signature lets other platforms return None"
        )]
        pub(super) fn cswitches() -> Option<u64> {
            let r = rusage();
            Some((r.ru_nvcsw + r.ru_nivcsw) as u64)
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

        /// Anonymous resident pages (heap, stacks): RSS minus file-backed / shared.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[expect(
            clippy::unnecessary_wraps,
            reason = "the shared signature lets other platforms return None"
        )]
        pub(super) fn private_rss() -> Option<u64> {
            Some(status("RssAnon:") * 1024)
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
        pub(super) fn private_rss() -> Option<u64> {
            None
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

    /// Peak private commit ("Peak Private Bytes"), bytes.
    #[cfg(windows)]
    pub fn peak_commit() -> u64 {
        imp::peak_commit()
    }

    /// Context switches of this process (Windows: its live threads; Unix:
    /// voluntary + involuntary, `getrusage`).
    pub fn cswitches() -> Option<u64> {
        imp::cswitches()
    }

    /// CPU cycles of the kernel's System process (Windows), where WinHTTP's
    /// HTTP/3 runs (http.sys + msquic.sys) and no client process is charged.
    pub fn system_cycles() -> Option<u64> {
        #[cfg(windows)]
        return imp::system_cycles();
        #[cfg(not(windows))]
        None
    }

    /// CPU time and peak working set (bytes) of an exited child (its handle stays open
    /// until the `Child` drops).
    #[cfg(windows)]
    pub fn child_usage(child: &std::process::Child) -> (Duration, u64) {
        use std::os::windows::io::AsRawHandle;
        let h = child.as_raw_handle();
        (imp::cpu_of(h), imp::mem_of(h).PeakWorkingSetSize as u64)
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

    /// Resident pages private to this process (no shared DLL / image pages), bytes.
    pub fn private_rss() -> Option<u64> {
        imp::private_rss()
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
        let sizes = Sizes::from_args();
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

    /// Warm up at a tenth of `n`, then measure rounds of `n` until [`ROUNDS_WALL`] has
    /// passed; per-op metrics cover every measured round, percentiles the last round's
    /// samples (reported as `name`).
    fn warm<E: Exec, F: Future<Output = Vec<u64>>>(
        rt: &E,
        n: usize,
        name: &str,
        f: impl Fn(usize) -> F,
    ) {
        rt.block_on(f((n / 10).max(1)));
        let p = Probe::start();
        let mut rounds = 0;
        let mut samples = loop {
            let samples = rt.block_on(f(n));
            rounds += 1;
            if p.elapsed() >= ROUNDS_WALL {
                break samples;
            }
        };
        p.finish(n * rounds);
        percentiles(name, &mut samples);
    }

    /// Wall time the measured rounds of a scenario fill. One round of a fast scenario
    /// is milliseconds (`blocking`: 10k calls in ~5 ms on `rt`), where a single
    /// preemption, a core migration or a pool thread starting late moves the result
    /// by tens of percent between processes.
    const ROUNDS_WALL: Duration = Duration::from_secs(1);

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

/// Wraps a single-threaded runtime's handle or future (compio, monoio, glommio) as
/// `Send`. [`runtime::Exec`] is shaped for work-stealing runtimes; on these every task
/// stays on the thread that spawned it, so nothing is ever actually sent.
#[derive(Debug)]
pub struct Local<F>(pub F);

// SAFETY: used only by thread-per-core adapters, whose tasks never leave their thread.
unsafe impl<F> Send for Local<F> {}

impl<F: std::future::Future> std::future::Future for Local<F> {
    type Output = F::Output;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<F::Output> {
        // SAFETY: structural pin projection; `Local` never moves its field.
        unsafe { self.map_unchecked_mut(|s| &mut s.0) }.poll(cx)
    }
}

/// `n` WebSocket echo round trips: `round` sends [`WS_MSG`] and awaits the echo.
pub async fn ws_rounds(n: usize, mut round: impl AsyncFnMut()) {
    let mut lat = Vec::with_capacity(n);
    let p = Probe::start();
    for _ in 0..n {
        let t = Instant::now();
        round().await;
        lat.push(ns_since(t) / 1000);
    }
    p.finish(n);
    percentiles("rtt_us", &mut lat);
}

/// Rustls client config for the loopback server: same provider as the server,
/// certificate verification skipped (every system skips it).
#[cfg(feature = "tls")]
pub mod tls {
    use std::sync::Arc;

    use rustls::DigitallySignedStruct;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

    #[derive(Debug)]
    struct AcceptAny(Arc<CryptoProvider>);

    impl ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    /// Client config (aws-lc-rs, TLS 1.2 + 1.3) that accepts any server certificate.
    pub fn insecure() -> Arc<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth();
        Arc::new(config)
    }
}

/// The net scenarios (`cold`, `seq`, `handshake`, `conc`, `big`, `sse`, `ttfb`) written
/// once for blocking clients; concurrency = [`CONC_CLIENTS`] OS threads sharing the client.
pub mod blocking {
    use std::time::Instant;

    use crate::{
        Args, CLOSE, CONC_CLIENTS, Header, Probe, Sizes, SseParser, ns_since, percentiles, report,
    };

    /// A blocking HTTP client under test.
    pub trait Client: Sync {
        /// Reuses connections. Without, `seq` / `conc` run [`Sizes::handshake`] requests,
        /// since each one is a new connection.
        const POOLED: bool = true;

        /// GET `url` with an optional extra `header` ([`CLOSE`] only), feeding the body
        /// to `sink`; returns the time to headers in ns.
        fn get(&self, url: &str, header: Option<Header>, sink: &mut dyn FnMut(&[u8])) -> u64;

        /// POST `body` to `url`; returns the byte count the server echoes (`/upload`).
        fn post(&self, url: &str, body: &'static [u8]) -> usize {
            let _ = (url, body);
            crate::unsupported("upload")
        }
    }

    fn get(c: &impl Client, url: &str, header: Option<Header>) -> (u64, usize) {
        let mut n = 0;
        let ttfb = c.get(url, header, &mut |b| n += b.len());
        (ttfb, n)
    }

    /// Run `args.scenario` against `args.arg` (base URL); `t0` = start of `main`.
    pub fn run<C: Client>(t0: Instant, args: &Args, c: &C) {
        let sizes = Sizes::from_args();
        let base = &args.arg;
        let small = format!("{base}/small");
        match args.scenario.as_str() {
            "noop" => {}
            "cold" => crate::report_cold(t0, get(c, &small, None).1),
            "seq" | "handshake" => {
                let close = (args.scenario == "handshake").then_some(CLOSE);
                let n = if close.is_some() || !C::POOLED {
                    sizes.handshake
                } else {
                    sizes.seq
                };
                get(c, &small, close);
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    get(c, &small, close);
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(n);
                percentiles("lat_us", &mut lat);
            }
            "conc" => {
                let total = if C::POOLED {
                    sizes.conc
                } else {
                    sizes.handshake
                };
                let per = (total / CONC_CLIENTS).max(1);
                let p = Probe::start();
                std::thread::scope(|s| {
                    for _ in 0..CONC_CLIENTS {
                        s.spawn(|| {
                            for _ in 0..per {
                                get(c, &small, None);
                            }
                        });
                    }
                });
                p.finish(per * CONC_CLIENTS);
                crate::settled_memory();
            }
            "big" => {
                let url = format!("{base}/big");
                let p = Probe::start();
                let bytes: usize = (0..sizes.big).map(|_| get(c, &url, None).1).sum();
                assert_eq!(bytes, sizes.big * crate::BIG_LEN, "short body");
                report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(sizes.big);
            }
            "burst" => burst(c, &small, sizes.burst),
            "up1m" | "up10m" => {
                let (len, n) = crate::upload(&args.scenario, &sizes);
                let (url, body) = (format!("{base}/upload"), crate::upload_body(len));
                assert_eq!(c.post(&url, body), len, "server count"); // warm-up
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    assert_eq!(c.post(&url, body), len, "server count");
                    lat.push(ns_since(t) / 1000);
                }
                report("mb_s", (n * len) as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(n);
                percentiles("lat_us", &mut lat);
                crate::settled_memory();
            }
            "sse" => {
                get(c, &small, None); // warm-up: cold has its own row
                let p = Probe::start();
                let mut parser = SseParser::default();
                c.get(&format!("{base}/sse"), None, &mut |b| parser.feed(b));
                assert_eq!(parser.events, crate::SSE_EVENTS, "event count");
                p.finish(parser.events);
            }
            "ttfb" => {
                report("cold_ms", get(c, base, None).0 as f64 / 1e6);
                let mut warm: Vec<u64> = (0..10).map(|_| get(c, base, None).0 / 1000).collect();
                percentiles("warm_us", &mut warm);
            }
            other => crate::unsupported(other),
        }
    }

    /// `burst`: one persistent thread per client, so the rounds measure the
    /// client, not 64 thread spawns each.
    fn burst(c: &impl Client, small: &str, rounds: usize) {
        get(c, small, None);
        let gate = std::sync::Barrier::new(CONC_CLIENTS + 1);
        let mut lat = Vec::with_capacity(rounds);
        let p = Probe::start();
        std::thread::scope(|s| {
            for _ in 0..CONC_CLIENTS {
                s.spawn(|| {
                    for _ in 0..rounds {
                        gate.wait();
                        get(c, small, None);
                        gate.wait();
                    }
                });
            }
            for _ in 0..rounds {
                let t = Instant::now();
                gate.wait();
                gate.wait();
                lat.push(ns_since(t) / 1000);
                std::thread::sleep(crate::BURST_GAP);
            }
        });
        p.finish(rounds * CONC_CLIENTS);
        percentiles("lat_us", &mut lat);
        crate::settled_memory();
    }

    /// Drain `body` into `sink` through a stack buffer.
    pub fn drain(mut body: impl std::io::Read, sink: &mut dyn FnMut(&[u8])) {
        let mut buf = [0; 16 * 1024];
        loop {
            match body.read(&mut buf).expect("body") {
                0 => return,
                k => sink(&buf[..k]),
            }
        }
    }
}

/// The same net scenarios for async clients, driven inside the adapter's `block_on`.
pub mod asynch {
    use std::time::Instant;

    use crate::{
        Args, CLOSE, CONC_CLIENTS, Header, Probe, Sizes, SseParser, ns_since, percentiles, report,
    };

    /// An async HTTP client under test.
    pub trait Client {
        /// GET `url` with an optional extra `header` ([`CLOSE`] only), feeding the body
        /// to `sink`; returns the time to headers in ns.
        fn get(
            &self,
            url: &str,
            header: Option<Header>,
            sink: impl FnMut(&[u8]),
        ) -> impl Future<Output = u64>;

        /// POST `body` to `url`; returns the byte count the server echoes (`/upload`).
        fn post(&self, url: &str, body: &'static [u8]) -> impl Future<Output = usize> {
            let _ = (url, body);
            async { crate::unsupported("upload") }
        }
    }

    async fn get(c: &impl Client, url: &str, header: Option<Header>) -> (u64, usize) {
        let mut n = 0;
        let ttfb = c.get(url, header, |b| n += b.len()).await;
        (ttfb, n)
    }

    /// Run `args.scenario`; `conc(url, per)` runs [`CONC_CLIENTS`] tasks of `per` GETs
    /// each on the adapter's runtime and awaits them (`burst` calls it once per round).
    pub async fn run<C: Client>(
        t0: Instant,
        args: &Args,
        c: &C,
        conc: impl AsyncFn(String, usize),
    ) {
        let sizes = Sizes::from_args();
        let base = &args.arg;
        let small = format!("{base}/small");
        match args.scenario.as_str() {
            "noop" => {}
            "cold" => crate::report_cold(t0, get(c, &small, None).await.1),
            "seq" | "handshake" => {
                let close = (args.scenario == "handshake").then_some(CLOSE);
                let n = if close.is_some() {
                    sizes.handshake
                } else {
                    sizes.seq
                };
                get(c, &small, close).await;
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    get(c, &small, close).await;
                    lat.push(ns_since(t) / 1000);
                }
                p.finish(n);
                percentiles("lat_us", &mut lat);
            }
            "conc" => {
                let per = sizes.conc / CONC_CLIENTS;
                let p = Probe::start();
                conc(small, per).await;
                p.finish(per * CONC_CLIENTS);
                crate::settled_memory();
            }
            "big" => {
                let url = format!("{base}/big");
                let p = Probe::start();
                let mut bytes = 0;
                for _ in 0..sizes.big {
                    bytes += get(c, &url, None).await.1;
                }
                assert_eq!(bytes, sizes.big * crate::BIG_LEN, "short body");
                report("mb_s", bytes as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(sizes.big);
            }
            "burst" => {
                get(c, &small, None).await;
                let mut lat = Vec::with_capacity(sizes.burst);
                let p = Probe::start();
                for _ in 0..sizes.burst {
                    let t = Instant::now();
                    conc(small.clone(), 1).await;
                    lat.push(ns_since(t) / 1000);
                    crate::sleep(crate::BURST_GAP).await;
                }
                p.finish(sizes.burst * CONC_CLIENTS);
                percentiles("lat_us", &mut lat);
                crate::settled_memory();
            }
            "up1m" | "up10m" => {
                let (len, n) = crate::upload(&args.scenario, &sizes);
                let (url, body) = (format!("{base}/upload"), crate::upload_body(len));
                assert_eq!(c.post(&url, body).await, len, "server count"); // warm-up
                let mut lat = Vec::with_capacity(n);
                let p = Probe::start();
                for _ in 0..n {
                    let t = Instant::now();
                    assert_eq!(c.post(&url, body).await, len, "server count");
                    lat.push(ns_since(t) / 1000);
                }
                report("mb_s", (n * len) as f64 / 1e6 / p.elapsed().as_secs_f64());
                p.finish(n);
                percentiles("lat_us", &mut lat);
                crate::settled_memory();
            }
            "sse" => {
                get(c, &small, None).await; // warm-up: cold has its own row
                let p = Probe::start();
                let mut parser = SseParser::default();
                c.get(&format!("{base}/sse"), None, |b| parser.feed(b))
                    .await;
                assert_eq!(parser.events, crate::SSE_EVENTS, "event count");
                p.finish(parser.events);
            }
            "ttfb" => {
                report("cold_ms", get(c, base, None).await.0 as f64 / 1e6);
                let mut warm = Vec::new();
                for _ in 0..10 {
                    warm.push(get(c, base, None).await.0 / 1000);
                }
                percentiles("warm_us", &mut warm);
            }
            other => crate::unsupported(other),
        }
    }
}

/// `ws` target from a base URL: (`ws[s]://…/ws`, `host:port`, TLS?).
pub fn ws_target(base: &str) -> (String, String, bool) {
    let (scheme, addr) = base.split_once("://").expect("base URL");
    let tls = scheme == "https";
    let ws = if tls { "wss" } else { "ws" };
    (format!("{ws}://{addr}/ws"), addr.to_owned(), tls)
}

/// Run a measurement under CPU load, with each load thread ready before it starts.
pub fn with_load<T>(threads: usize, measure: impl FnOnce() -> T) -> T {
    use std::sync::Barrier;
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let done = AtomicBool::new(false);
    let ready = Barrier::new(threads + 1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                ready.wait();
                while !done.load(Ordering::Relaxed) {
                    std::hint::black_box(cpu_work(2048));
                }
            });
        }
        ready.wait();
        let _stop = Stop(&done);
        measure()
    })
}
