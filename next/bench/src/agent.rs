//! The `agent` scenarios: what an AI coding agent's network stack does all day. A few
//! long-lived TLS requests that stream LLM tokens as SSE, long idle gaps between turns,
//! occasional parallel tool GETs, a WebSocket now and then, and connections the server
//! closes while the client is idle. Written once against [`Client`]; each system adapts.
//!
//! The child prints `metric value` lines plus `sync <name>` (then waits for an acknowledgment
//! so the driver can snapshot the process from outside while it is quiescent) and
//! `sample <name>` (snapshot without pausing). The driver derives CPU, context switches,
//! threads, handles and memory from those snapshots, so every system (Rust or JS) is
//! measured the same way. `mark stale` additionally makes the driver close every idle
//! server-side connection (a server idle timeout, compressed).
//!
//! Server (driver, `https://localhost:<port>`): `POST /agent/stream?ttft=&n=&gap=`
//! reads the body, waits `ttft` ms, then sends `n` ~60-byte `data:` events in bursts of
//! [`BURST`] every `gap` ms, each stamped with its send time (`"ts"`, µs since the Unix
//! epoch), then `data: [DONE]`. `GET /agent/tool?delay=` answers ~2 KB after `delay` ms;
//! `/ws` echoes.

use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant, SystemTime};

use atomic_waker::AtomicWaker;

use crate::report;

/// Server delay before the first token of a turn (model time-to-first-token), ms.
pub const TTFT_MS: u64 = 200;
/// Events per turn.
pub const EVENTS: usize = 1000;
/// Events per server write.
pub const BURST: usize = 6;
/// Gap between bursts, ms (1000 events ≈ 167 bursts ≈ 2.5 s per turn).
pub const GAP_MS: u64 = 15;
/// Request body (prompt + context), bytes.
pub const BODY_LEN: usize = 100 * 1024;
/// Parallel tool GETs in `agent_mixed`.
pub const TOOLS: usize = 6;
/// Server delay of a tool GET, ms.
pub const TOOL_DELAY_MS: u64 = 50;
/// WebSocket echo round trips per open / close cycle.
pub const WS_ROUNDS: usize = 10;

/// Idle window of the agent workload.
pub fn idle_window() -> Duration {
    Duration::from_secs(crate::child_arg(5, 20))
}

/// Turns of the soak workload.
pub fn soak_turns() -> usize {
    crate::child_arg(6, 1000)
}

/// `{base}/agent/stream?...`.
pub fn stream_url(base: &str, ttft_ms: u64, events: usize, gap_ms: u64) -> String {
    format!("{base}/agent/stream?ttft={ttft_ms}&n={events}&gap={gap_ms}")
}

/// `{base}/agent/tool?delay=`[`TOOL_DELAY_MS`].
pub fn tool_url(base: &str) -> String {
    format!("{base}/agent/tool?delay={TOOL_DELAY_MS}")
}

/// `wss://…/ws` for an `https://` base.
pub fn ws_url(base: &str) -> String {
    crate::ws_target(base).0
}

/// The ~100 KB JSON request body: a chat-completions request with a long context.
pub fn body() -> &'static [u8] {
    static B: OnceLock<Vec<u8>> = OnceLock::new();
    B.get_or_init(|| {
        let mut b = br#"{"model":"bench-1","stream":true,"max_tokens":4096,"messages":["#.to_vec();
        let line =
            "fn main() { println!(\\\"hello, world\\\"); } // context line of a source file\\n";
        let mut i = 0;
        while b.len() < BODY_LEN - 200 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let _ = write!(b, r#"{{"role":"{role}","content":""#);
            for _ in 0..16 {
                b.extend_from_slice(line.as_bytes());
            }
            b.extend_from_slice(b"\"},");
            i += 1;
        }
        b.extend_from_slice(br#"{"role":"user","content":"continue"}]}"#);
        b
    })
}

/// Microseconds since the Unix epoch (precise system time: comparable with the server's stamps).
pub fn epoch_us() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Synchronize with the runner while it takes a process snapshot.
#[expect(clippy::print_stdout, reason = "the report protocol is stdout")]
pub fn mark(name: &str) {
    println!("sync {name}");
    let mut ack = String::new();
    assert!(
        std::io::stdin()
            .read_line(&mut ack)
            .expect("snapshot acknowledgment")
            > 0,
        "runner closed stdin"
    );
}

/// `sample <name>`: the driver snapshots the process (no pause).
#[expect(clippy::print_stdout, reason = "the report protocol is stdout")]
pub fn sample(name: &str) {
    println!("sample {name}");
}

/// One streamed turn as the client saw it.
#[derive(Debug)]
pub struct Turn {
    start: Instant,
    /// Request start → first event.
    pub first: Option<Duration>,
    /// Per-event delivery lag: client receive − server send stamp, µs.
    pub lags: Vec<u64>,
    /// Events received (excluding `[DONE]`).
    pub events: usize,
    /// `[DONE]` seen.
    pub done: bool,
    /// Report `cold_epoch_us` + `sample first` at the first event.
    cold: bool,
}

impl Turn {
    /// A turn starting now.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            first: None,
            lags: Vec::with_capacity(EVENTS),
            events: 0,
            done: false,
            cold: false,
        }
    }

    /// The process's first turn: also reports the first event's wall-clock time.
    pub fn cold() -> Self {
        Self {
            cold: true,
            ..Self::new()
        }
    }

    /// One SSE event's `data`.
    pub fn on_event(&mut self, data: &[u8]) {
        if data == b"[DONE]" {
            self.done = true;
            return;
        }
        let now = epoch_us();
        if self.first.is_none() {
            self.first = Some(self.start.elapsed());
            if self.cold {
                report("cold_epoch_us", now as f64);
                sample("first");
            }
        }
        self.events += 1;
        if let Some(ts) = stamp(data) {
            self.lags.push(now.saturating_sub(ts));
        }
    }

    /// All `n` events and `[DONE]` arrived.
    ///
    /// # Errors
    /// A short stream (description).
    pub fn check(self, n: usize) -> Result<Self, String> {
        if self.events == n && self.done && self.lags.len() == n {
            Ok(self)
        } else {
            Err(format!(
                "short stream: {} events ({} stamped), done {}",
                self.events,
                self.lags.len(),
                self.done
            ))
        }
    }

    /// `{p}_added_ms` (first event beyond `ttft_ms`), `{p}_lag_{p50,p99,max}_us`,
    /// `{p}_jit_{p50,p99}_us` (lag minus the turn's minimum), `{p}_wall_ms`.
    pub fn report(&self, p: &str, ttft_ms: u64) {
        if let Some(f) = self.first {
            report(
                &format!("{p}_added_ms"),
                f.as_secs_f64() * 1e3 - ttft_ms as f64,
            );
        }
        let mut lags = self.lags.clone();
        lags.sort_unstable();
        if !lags.is_empty() {
            let at = |q: f64| lags[((lags.len() - 1) as f64 * q) as usize] as f64;
            report(&format!("{p}_lag_p50_us"), at(0.5));
            report(&format!("{p}_lag_p99_us"), at(0.99));
            report(&format!("{p}_lag_max_us"), at(1.0));
            // Jitter: lag above the turn's best (needs no shared clock).
            report(&format!("{p}_jit_p50_us"), at(0.5) - lags[0] as f64);
            report(&format!("{p}_jit_p99_us"), at(0.99) - lags[0] as f64);
        }
        report(
            &format!("{p}_wall_ms"),
            self.start.elapsed().as_secs_f64() * 1e3,
        );
    }
}

impl Default for Turn {
    fn default() -> Self {
        Self::new()
    }
}

/// The `"ts":<digits>` stamp of an event.
fn stamp(data: &[u8]) -> Option<u64> {
    let i = memchr::memmem::find(data, b"\"ts\":")? + 5;
    let digits = data[i..].iter().take_while(|b| b.is_ascii_digit());
    let mut v = 0u64;
    let mut any = false;
    for &d in digits {
        v = v * 10 + u64::from(d - b'0');
        any = true;
    }
    any.then_some(v)
}

/// An HTTP client under test, as an agent uses it.
pub trait Client {
    /// `POST url` with [`body`] (`content-type: application/json`, `accept:
    /// text/event-stream`), parsing the SSE response and calling [`Turn::on_event`]
    /// per event; returns the turn once the body ends.
    fn stream(&self, url: String, turn: Turn) -> impl Future<Output = Result<Turn, String>>;
    /// `GET url`, body drained; returns its length.
    fn get(&self, url: String) -> impl Future<Output = Result<usize, String>>;
    /// Open a WebSocket at `url`, [`WS_ROUNDS`] echo round trips, close. `None` = the
    /// client has no WebSocket support.
    fn ws_cycle(&self, url: String) -> impl Future<Output = Option<Result<(), String>>> {
        let _ = url;
        async { None }
    }
}

/// A turn: stream and verify.
async fn turn<C: Client>(c: &C, url: &str, n: usize, t: Turn) -> Result<Turn, String> {
    c.stream(url.to_owned(), t).await?.check(n)
}

/// `TOOLS` parallel tool GETs; returns each latency beyond the server delay, µs.
async fn tools<C: Client>(c: &C, base: &str, k: usize) -> Result<Vec<u64>, String> {
    let url = tool_url(base);
    let gets = (0..k).map(|_| {
        let url = url.clone();
        async move {
            let t = Instant::now();
            let n = c.get(url).await?;
            if n < 1024 {
                return Err(format!("short tool body {n}"));
            }
            Ok((t.elapsed().as_micros() as u64).saturating_sub(TOOL_DELAY_MS * 1000))
        }
    });
    join_all(gets.collect()).await.into_iter().collect()
}

/// Run `scenario` (`agent` = the session, `agent_soak`, `noop`); `sleep` is the
/// runtime's timer (an idle agent parks in it).
pub async fn run<C: Client, S: Future<Output = ()>>(
    t0: Instant,
    scenario: &str,
    base: &str,
    c: &C,
    sleep: impl Fn(Duration) -> S,
) {
    match scenario {
        "noop" => {}
        "agent" => session(t0, base, c, sleep).await,
        "agent_idle" => {
            let events = crate::scale(EVENTS, crate::child_arg(4, 1.0));
            let url = stream_url(base, 0, events, GAP_MS);
            turn(c, &url, events, Turn::new())
                .await
                .expect("turn before idle");
            mark("idle_start");
            sleep(idle_window()).await;
            mark("idle_end");
        }
        "agent_soak" => soak(base, c, sleep).await,
        other => crate::unsupported(other),
    }
}

/// cold → turn → 2 warm turns → idle → mixed → stale → end.
async fn session<C: Client, S: Future<Output = ()>>(
    t0: Instant,
    base: &str,
    c: &C,
    sleep: impl Fn(Duration) -> S,
) {
    let fail = |what: &str, e: String| -> ! { panic!("{what}: {e}") };
    let events = crate::scale(EVENTS, crate::child_arg(4, 1.0));
    let paced = stream_url(base, TTFT_MS, events, GAP_MS);
    // agent_cold: process start → first event (no model delay).
    let t = turn(
        c,
        &stream_url(base, 0, events, GAP_MS),
        events,
        Turn::cold(),
    )
    .await
    .unwrap_or_else(|e| fail("cold turn", e));
    report(
        "cold_main_ms",
        (t.first.unwrap_or_default() + (t.start - t0)).as_secs_f64() * 1e3,
    );
    mark("cold");
    // agent_turn: the first warm turn.
    mark("turn_start");
    let t = turn(c, &paced, events, Turn::new())
        .await
        .unwrap_or_else(|e| fail("turn", e));
    mark("turn_end");
    t.report("turn", TTFT_MS);
    // agent_warm: the 3rd and 4th turns.
    mark("warm_start");
    let mut added = 0.0;
    for _ in 0..2 {
        let t = turn(c, &paced, events, Turn::new())
            .await
            .unwrap_or_else(|e| fail("warm turn", e));
        added += t.first.unwrap_or_default().as_secs_f64() * 1e3 - TTFT_MS as f64;
    }
    mark("warm_end");
    report("warm_added_ms", added / 2.0);
    // agent_idle: pool + runtime alive, nothing to do.
    mark("idle_start");
    sleep(idle_window()).await;
    mark("idle_end");
    // agent_mixed: a turn with parallel tool GETs half a second in.
    mark("mixed_start");
    let (t, gets) = join2(turn(c, &paced, events, Turn::new()), async {
        sleep(Duration::from_millis(500)).await;
        tools(c, base, TOOLS).await
    })
    .await;
    mark("mixed_end");
    t.unwrap_or_else(|e| fail("mixed turn", e))
        .report("mixed", TTFT_MS);
    let mut gets = gets.unwrap_or_else(|e| fail("tool GETs", e));
    gets.sort_unstable();
    report("tool_p50_ms", gets[gets.len() / 2] as f64 / 1e3);
    report("tool_max_ms", gets[gets.len() - 1] as f64 / 1e3);
    // agent_stale: the server closed the idle connections; the next turn must work.
    mark("stale");
    match turn(c, &paced, events, Turn::new()).await {
        Ok(t) => {
            report("stale_ok", 1.0);
            t.report("stale", TTFT_MS);
        }
        Err(e) => {
            report("stale_ok", 0.0);
            eprintln_err(&format!("stale turn failed: {e}"));
            let t = turn(c, &paced, events, Turn::new())
                .await
                .unwrap_or_else(|e| fail("turn after stale failure", e));
            t.report("stale_retry", TTFT_MS);
        }
    }
    mark("end");
}

/// Many fast turns in one process with every kind of event mixed in; the driver
/// samples memory / handles / threads every 10 turns.
async fn soak<C: Client, S: Future<Output = ()>>(base: &str, c: &C, sleep: impl Fn(Duration) -> S) {
    const N: usize = 200;
    let url = stream_url(base, 0, N, 0);
    let ws = ws_url(base);
    let (mut fails, mut ws_ok) = (0, 0);
    let p = crate::Probe::start();
    sample("soak_0");
    let turns = soak_turns();
    for i in 1..=turns {
        if let Err(e) = turn(c, &url, N, Turn::new()).await {
            fails += 1;
            eprintln_err(&format!("soak turn {i}: {e}"));
        }
        if i % 25 == 0 && tools(c, base, 4).await.is_err() {
            fails += 1;
        }
        if i % 40 == 0 {
            match c.ws_cycle(ws.clone()).await {
                Some(Ok(())) => ws_ok += 1,
                Some(Err(e)) => {
                    fails += 1;
                    eprintln_err(&format!("soak ws {i}: {e}"));
                }
                None => {}
            }
        }
        if i % 50 == 0 {
            mark("stale");
        }
        if i % 100 == 0 {
            sleep(Duration::from_secs(2)).await;
        }
        if i % 10 == 0 {
            sample(&format!("soak_{i}"));
        }
    }
    report("soak_fail", f64::from(fails));
    report("soak_ws", f64::from(ws_ok));
    report("soak_wall_s", p.elapsed().as_secs_f64());
}

#[expect(clippy::print_stderr, reason = "diagnostic for the driver")]
fn eprintln_err(msg: &str) {
    eprintln!("{msg}");
}

/// Poll every future in one task until all are done (no spawning: works on any runtime).
pub async fn join_all<F: Future>(futs: Vec<F>) -> Vec<F::Output> {
    let mut futs: Vec<Pin<Box<F>>> = futs.into_iter().map(Box::pin).collect();
    let mut outs: Vec<Option<F::Output>> = futs.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (f, o) in futs.iter_mut().zip(&mut outs) {
            if o.is_none() {
                match f.as_mut().poll(cx) {
                    Poll::Ready(v) => *o = Some(v),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outs.into_iter().flatten().collect()
}

/// Both futures, in one task.
pub async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (Box::pin(a), Box::pin(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none()
            && let Poll::Ready(v) = a.as_mut().poll(cx)
        {
            ra = Some(v);
        }
        if rb.is_none()
            && let Poll::Ready(v) = b.as_mut().poll(cx)
        {
            rb = Some(v);
        }
        if ra.is_some() && rb.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (ra.expect("a"), rb.expect("b"))
}

/// Run blocking `f` on a new OS thread; the future resolves with its result (adapts
/// blocking clients: a real agent on one would also use a thread per parallel call).
pub fn off_thread<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> {
    struct Slot<T> {
        value: Mutex<Option<T>>,
        waker: AtomicWaker,
    }
    let slot = Arc::new(Slot {
        value: Mutex::new(None),
        waker: AtomicWaker::new(),
    });
    let s = Arc::clone(&slot);
    std::thread::spawn(move || {
        let v = f();
        *s.value.lock().expect("slot") = Some(v);
        s.waker.wake();
    });
    std::future::poll_fn(move |cx| {
        slot.waker.register(cx.waker());
        match slot.value.lock().expect("slot").take() {
            Some(v) => Poll::Ready(v),
            None => Poll::Pending,
        }
    })
}

/// Minimal `block_on` (thread park / unpark) for blocking clients.
pub fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
