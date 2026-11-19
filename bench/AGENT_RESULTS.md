# agent-workload results

What an AI coding agent's network stack does all day: a long-lived process makes a few
TLS requests that stream LLM tokens as SSE, then sits idle between turns, occasionally
fires parallel tool GETs, opens a WebSocket now and then, and finds that the server closed
its pooled connection while it was idle. Not a request-rate benchmark.

- date (UTC): 2026-11-18, commit 574efc8 (main checkout, `cross-os-hardening`)
- Windows 11 10.0.26340, Intel Family 6 Model 186 (16 logical), forced full speed
  (`foreground_speed()`, EcoQoS opted out for every child, as in RESULTS.md)
- 5 session runs + 2 soak runs (1000 turns) per system, systems shuffled per run, one fresh
  process per run; plus one 4000-turn soak for five systems (below)
- reproduce: `cargo build --release --bins && BENCH_ONLY=agent target/release/bench`
  (`BENCH_AGENT_ONLY=net,reqwest`, `BENCH_SOAK_TURNS`, `BENCH_AGENT_IDLE_SECS`, ...; see
  `src/agent_group.rs`); the driver writes this file's tables (`BENCH_AGENT_OUT`)

**Noise.** Five Codex agents were compiling and benchmarking on the same machine for the
whole run. Treat the numbers accordingly:
- Low noise (spread < ~10 %, trust differences > 10 %): memory (private bytes, working set),
  handles, threads, idle wakeups, Mcycles per turn, binary size.
- Medium (spread 20-50 %): `main_ms` (cold start from `main`), `added_ms`, jitter p50.
- High (spread up to 10x, read medians only, differences < 2x are not significant):
  `cold_ms` (spawn → first event: image load and Defender scans under heavy load),
  `lag/jit_p99`, `lag_max`, `tool_*_ms`, and anything in `cpu_ms` (15.6 ms OS tick; use
  Mcycles instead).
- Absolute `lag_*` for Bun and Node is not meaningful (their clocks are milliseconds off the
  server's; values go negative). Use `jit_*` (lag above the turn's best event), which needs
  no shared clock.

## headline (medians; priority metrics: memory, CPU, idle cost, cold start, leaks, size)

| system | size KB | cold main ms | warm Mcycles/turn | idle Mcycles/20 s | idle wakeups/s | idle threads | idle handles | idle private KB | idle WS KB | peak WS KB | soak B/turn (1000 / 4000 turns) | soak handles (4000 turns) | warm +ms | stale ok |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net (WinHTTP, default) | 540 | 52.7 | 87.7 | 1.61 | 0.45 | 9 | 366 | 3332 | 13660 | 14200 | 1950 / 648 | +0 | 1.63 | 5/5 |
| net-winsock | 757 | 22.0 | 64.5 | 2.49 | 0.35 | 8 | 163 | 1804 | 8824 | 9468 | 1161 / 524 | +9 | 1.48 | 5/5 |
| net-s (WinHTTP) | 519 | 60.7 | 83.9 | 1.67 | 0.50 | 9 | 365 | 3336 | 13588 | 14088 | 1661 / – | – | 1.42 | 5/5 |
| net-z (WinHTTP) | 507 | 70.8 | 89.9 | 2.02 | 0.55 | 9 | 367 | 3416 | 13644 | 14260 | 2551 / – | – | 1.63 | 5/5 |
| net-s-winsock | 692 | 23.6 | 62.9 | 2.45 | 0.50 | 7 | 163 | 1780 | 8852 | 9536 | 1307 / 642 | +11 | 1.27 | 5/5 |
| net-z-winsock | 666 | 22.8 | 67.7 | 1.96 | 0.35 | 7 | 163 | 1768 | 8832 | 9300 | 871 / – | – | 1.34 | 5/5 |
| reqwest (rustls) | 3349 | 59.3 | 90.3 | 1.99 | 0.50 | 23 | 133 | 2612 | 9508 | 10052 | 610 / 254 | −146 | 1.28 | 5/5 |
| reqwest-native (SChannel) | 1123 | 63.0 | 105 | 1.73 | 0.50 | 24 | 310 | 4056 | 12244 | 12896 | 439 / – | – | 1.47 | 5/5 |
| hyper (rustls) | 2897 | 67.5 | 105 | 2.17 | 0.64 | 20 | 129 | 2420 | 8768 | 9276 | 662 / – | – | 1.40 | 5/5 |
| ureq (blocking) | 1711 | 17.4 | 43.3 | 1.74 | 0.35 | 5 | 112 | 1848 | 8460 | 12192 | 352 / 331 | −33 | 2.65 | 5/5 |
| Bun fetch | 112579 | 27.6 | 154 | 96.0 | 50.1 | 12 | 110 | 95988 | 27752 | 32232 | 5861 / – | – | 1.51 | 5/5 |
| Node fetch (undici) | 97743 | 334 | 413 | 176 | 6.05 | 15 | 233 | 61584 | 63412 | 71548 | 16278 / – | – | 12.0 | 5/5 |

Sizes: Rust binaries are each system's bench binary (net = `netvar/` builds: rt + net +
the bench session code, fat LTO, stripped, panic=abort; reqwest / hyper / ureq bins carry
the same bench code); Bun / Node = the runtime executable. Not measured: raw WinHTTP (the
existing `bench-winhttp` has no POST / streaming path), curl (`bench-curl` drives
`curl.exe`, one transfer per process: no long-lived session); HTTP/2 (the local server is
HTTP/1.1 only, no ALPN), so HTTP-version preference is untested here.

### what each metric means for an agent app

- **size KB**: download / install size of the CLI. net WinHTTP is the smallest full HTTP +
  TLS + WS client here (540 KB vs 1.1-3.3 MB for the Rust baselines, ~100 MB for Bun/Node).
- **cold main ms** (`agent_cold.main_ms`): `main` → first SSE event of the first request
  (runtime + client creation, DNS of `localhost`, TCP, TLS, 100 KB POST): the CLI's
  time-to-first-token overhead on a cold start. `cold_ms` (spawn → first event) adds image
  load and was dominated by machine load (see detail table).
- **warm Mcycles/turn**: CPU cycles the whole process spends on one 2.6 s streamed turn
  (upload 100 KB, receive 1000 events): battery / fan cost per turn. GetProcessTimes CPU ms
  is shown in the detail tables but is quantized to 15.6 ms.
- **idle Mcycles/20 s, wakeups/s, threads, handles, private KB, WS KB**: what the agent costs
  while the user reads or types (most of its life): CPU and timer wakeups with a pooled
  connection open, and resident / committed memory. Wakeups = context switches per second
  over 20 s, counted per thread.
- **peak WS KB**: the session's peak working set.
- **soak B/turn**: private-bytes growth per turn (least-squares slope after a 100-turn
  warm-up) over 1000 (and 4000) fast turns mixed with tool GETs, WebSocket cycles (net,
  Bun, Node), stale-connection closes and idle gaps: leaks show up here. **soak handles**:
  handle-count change over the 4000-turn run.
- **warm +ms** (`agent_warm.added_ms`): request start → first event minus the server's
  200 ms TTFT on a reused connection: client-side latency to first token on turns 2+.
- **stale ok**: the server shut down every idle pooled connection (FIN) 1 s before the
  next streamed POST; ok = that POST succeeded without the app retrying.

## correctness

- **agent_stale: no failures.** Every system completed the streamed POST after the server
  closed all 7 pooled connections (5/5 sessions each), and every soak run (1000 or 4000
  turns, a stale close every 50 turns: 20-80 events per run) had 0 failed turns, tool GETs or
  WebSocket cycles. The reconnect cost was 6-13 ms (median `agent_stale.added_ms`) vs ~1.5 ms
  on a live connection: net WinHTTP 12.3, net-winsock 7.6, reqwest 6.9, hyper 6.4, ureq 7.3,
  Bun 7.0, Node 8.5. This tests the FIN-before-reuse case. The race where the server closes
  while the request is being written is not covered.
- Every turn of every session delivered all 1000 events plus `[DONE]`. The bench checks this
  and would panic otherwise.
- WebSocket open / 10 echoes / close: 25 of 25 (1000 turns) and 100 of 100 (4000 turns)
  for net (both transports), Bun and Node. reqwest / hyper / ureq have no WebSocket client.

## leaks (soak)

- No system grows monotonically: `rising_frac` (share of 10-turn sample intervals where
  private bytes rose) is 0.2-0.4 for every Rust client. A steady leak would read ~1.0.
- **net grows slowly and the growth slows down.** WinHTTP: 1950 B/turn over turns
  100-1000, 648 B/turn over 100-4000 (+2.5 MB total, so ~0.3 KB/turn over turns
  1000-4000). Winsock: 1161 → 524 B/turn (+2.4 MB, ~0.35 KB/turn late). reqwest settles
  near 0.07 KB/turn and ureq near 0.3 KB/turn. That is ~0.3-1 MB per 1000 turns, so a
  heavy agent day (a few hundred turns) does not matter, but it is not flat yet. Worth a
  20k-turn soak with a heap profiler on `net` + `rt` to tell allocator / cache warm-up from
  a small per-request leak.
- Handles: net WinHTTP stays flat (±0 over 4000 turns). net-winsock gains +9 / +11 handles
  over 4000 turns and +1 thread, with the slope falling (0.97 → 0.17 per 100 turns), so it
  is probably lazily created pool / timer objects, not one leaked per request. Watch it in
  the same long soak. reqwest / hyper / reqwest-native shed ~20 tokio blocking-pool threads
  and their handles after idle gaps (negative growth).
- Bun (+5.9 KB/turn, rising 0.68) and Node (+16 KB/turn, rising 0.63) grow fastest, from a
  ~60-100 MB base (GC heaps).
- **Follow-up: the net growth was the heap, not net** (10k-turn soaks with `bench/soak`,
  which measures from inside the process). The numbers above came from binaries without
  the product's manifest, so they ran on the legacy NT heap; `harness.exe` uses the
  segment heap. On the NT heap, Rust live bytes (~150 KB), process-heap *allocated*
  bytes, handles (by object type) and threads stay flat for 10k turns. No net / rt
  allocation made after warm-up survives (tracking allocator). Only heap *commit* grows:
  freed 4-128 KB blocks stay committed in LFH buckets and backend fragments as TLS
  connections come and go. That covers WinHTTP's and SChannel's own blocks in the process
  heap (WinHTTP: +0.7 MB OS-side vs +0.3 MB Rust-side over 4500 turns, with Rust moved to a
  private heap) and net's I/O buffers (Winsock). Streams alone plateau. Stale closes, tool
  GETs and WS cycles (new connections) add each step, and the steps get smaller (bounded
  by the heap's bucket / segment reuse). The same soak on the segment heap is flat:
  WinHTTP −6 B/turn, Winsock −14 B/turn over turns 100-10000 (NT heap: +126 / +294).
  Bench binaries now embed `harness.manifest` (`bench/build.rs`). Handles: the +9 was
  thread-pool workers (Thread / Event handles) caught mid-lifecycle. Over 10k turns the
  handle count moves ±6 around a flat mean (Winsock 207-225, WinHTTP 377-390). Threads
  are `TppWorkerThread` pool workers plus `rt-iocp`, and the OS grows and trims them.
  The official soak after the change (4000 turns, one run): net WinHTTP 243 B/turn
  (+632 KB), net-winsock 59 B/turn (+24 KB, handles +1, threads −1), reqwest 51 B/turn.
  At 10k turns: net WinHTTP 72 B/turn (+348 KB, handles −8), net-winsock 33 B/turn
  (+196 KB, handles +1), 0 failures. What is left is noise-level (rising_frac 0.5-0.75
  over ±0.5 MB swings), not a per-turn leak.

## recommendation: defaults for the agent workload

1. **Transport: build with `winsock-transport`.** On this workload it beats WinHTTP on
   every priority metric except binary size: private bytes −1.5 MB (1804 vs 3332 KB idle,
   −46 %), working set −4.8 MB (8.8 vs 13.7 MB), handles 163 vs 366, 1-2 fewer threads,
   −26 % cycles per turn (64.5 vs 87.7 M), cold start `main` → first event 22 vs 53 ms,
   same warm latency (1.5 vs 1.6 ms), and a cheaper stale reconnect (7.6 vs 12.3 ms). Its
   private bytes and cycles also beat reqwest, hyper and reqwest-native (hyper's working
   set is ~equal), and only ureq (blocking, no async, no WebSocket) uses fewer cycles. Cost: +217 KB (757 vs 540 KB at opt-level 3).
   Idle cost is a wash: both are ~2 Mcycles / 20 s and < 0.5 wakeups/s. Before flipping the
   default, check the +9 handles / 4000 turns (above).
2. **opt-level: `[profile.release.package.net] opt-level = "s"`.** −65 KB on the winsock
   build (692 vs 757 KB; −21 KB on WinHTTP) with no measurable cost: warm 62.9 vs 64.5
   Mcycles/turn, cold 23.6 vs 22.0 ms, idle, jitter and memory all within noise. `"z"` saves
   another 26 KB (666 KB). Its numbers are also within noise here (67.7 Mcycles/turn), but
   its WinHTTP build was the slowest cold starter (70.8 ms) and z tends to hurt bulk
   transfers that this workload does not exercise, so `"s"` is the safer default. The best
   size/cost point measured is winsock + `"s"`: 692 KB, 1.8 MB private, 63 Mcycles/turn.
   Only net was rebuilt at s / z: rt was not. Size-optimizing rt as well is untested.
3. **Pool idle timeout: keep idle connections for >= 60-90 s.** Agent turns are tens of
   seconds apart. A reused connection costs ~1.5 ms to first token. A new one costs 7-12 ms
   on loopback, and on the internet a full TCP + TLS handshake (~1-3 RTT, 50-300 ms per
   turn). Node shows the cost of a short pool timeout: undici's 4 s keep-alive drops the
   connection during every 20 s idle gap, and its first turn after idle pays +10.5 ms here
   vs 1.5 ms for net. Since stale reuse is retried correctly (all systems, 0 failures), a
   long idle timeout has no correctness downside here. Set it just under the provider's
   server-side idle timeout to also avoid the write-while-closing race.
4. **Keepalive: no TCP keepalive needed while idle.** Idle wakeups are already 0.35-0.5/s
   with a pooled connection. Anything that adds periodic work while idle (keepalive probes
   more often than ~1/min, timers) would be the largest relative regression. Keep the idle
   path timer-free. Bun's 50 wakeups/s idle is the counter-example.
5. **HTTP version preference: not decided by this data.** The server is HTTP/1.1-only. For
   an agent that streams one turn at a time plus a few tool calls, h1 with a pool was enough
   here: tool GETs on 6 new parallel connections finished in 8-12 ms (p50, net) while the
   stream's jitter p99 stayed ~0.4-0.5 ms. Measure h2 (one connection, no extra handshakes
   for tool calls) before changing `Auto`.
6. **SSE read sizing: keep reads small.** Each 360 B burst cost ~2.3 (WinHTTP) / ~3.3
   (winsock) context switches (385 vs 555 per 167-burst turn) and arrived 0.13-0.16 ms
   after the server wrote it (jitter p50 ~130-150 µs for every Rust client). A bigger read
   buffer would not reduce per-burst wakeups (the server sends one small record per burst)
   and would cost memory. The lever for winsock's extra ~1 switch per burst is the
   completion → task hand-off (deliver on the thread that polls the body, i.e. one wake per
   burst). WinHTTP already does fewer switches, and winsock does fewer cycles.
7. **rt threads while idle: 7-9 threads total for net vs 20-24 for tokio.** The workload
   needs well under one core (64 M cycles per 2.6 s turn ≈ 1 % of one core). A worker cap
   of ~2 (or lazily started workers) would shave stacks and handles. The data does not show
   a CPU or wakeup cost from the current count, so this is a memory-only gain (thread stacks
   are mostly reserved, not committed).
8. **QoS / timer slack while idle: nothing to fix measured.** Idle CPU is ~2 Mcycles per 20 s
   (≈ 0.0 ms of CPU) for every Rust client. EcoQoS was forced off for this bench, so its
   effect on turn latency is not measured. With turns this cheap, letting the OS run the
   network threads at Utility / EcoQoS is safe on CPU grounds. Check `added_ms` / jitter
   with `BENCH_ECO=1` before making it the default.

Detail tables follow (driver output, median [min–max] over runs).

## driver headline (medians)

| system | size KB | cold ms | warm +ms | warm Mcycles/turn | idle Mcycles/20 s | idle wakeups/s | idle threads | idle private KB | idle WS KB | peak WS KB | soak B/turn | soak handles/100 turns | stale ok |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 540 | 82.6 | 1.63 | 87.7 | 1.61 | 0.45 | 9.00 | 3332 | 13660 | 14200 | 1950 | 0.03 | 1.00 |
| net-winsock | 757 | 160 | 1.48 | 64.5 | 2.49 | 0.35 | 8.00 | 1804 | 8824 | 9468 | 1161 | 0.97 | 1.00 |
| net-s | 519 | 105 | 1.42 | 83.9 | 1.67 | 0.50 | 9.00 | 3336 | 13588 | 14088 | 1661 | 0.02 | 1.00 |
| net-z | 507 | 132 | 1.63 | 89.9 | 2.02 | 0.55 | 9.00 | 3416 | 13644 | 14260 | 2551 | 0.03 | 1.00 |
| net-s-winsock | 692 | 74.7 | 1.27 | 62.9 | 2.45 | 0.50 | 7.00 | 1780 | 8852 | 9536 | 1307 | 0.98 | 1.00 |
| net-z-winsock | 666 | 66.5 | 1.34 | 67.7 | 1.96 | 0.35 | 7.00 | 1768 | 8832 | 9300 | 871 | 1.25 | 1.00 |
| reqwest | 3349 | 268 | 1.28 | 90.3 | 1.99 | 0.50 | 23.0 | 2612 | 9508 | 10052 | 610 | -0.47 | 1.00 |
| reqwest-native | 1123 | 264 | 1.47 | 105 | 1.73 | 0.50 | 24.0 | 4056 | 12244 | 12896 | 439 | -0.76 | 1.00 |
| hyper | 2897 | 476 | 1.40 | 105 | 2.17 | 0.64 | 20.0 | 2420 | 8768 | 9276 | 662 | -0.46 | 1.00 |
| ureq | 1711 | 159 | 2.65 | 43.3 | 1.74 | 0.35 | 5.00 | 1848 | 8460 | 12192 | 352 | -0.24 | 1.00 |
| bun | 112579 | 58.5 | 1.51 | 154 | 96.0 | 50.1 | 12.0 | 95988 | 27752 | 32232 | 5861 | -0.41 | 1.00 |
| node | 97743 | 505 | 12.0 | 413 | 176 | 6.05 | 15.0 | 61584 | 63412 | 71548 | 16278 | -0.15 | 1.00 |

### agent_cold (median [min–max])

| system | cold_ms | cpu_ms | main_ms | private_kb | threads | ws_kb |
|---|---:|---:|---:|---:|---:|---:|
| net | 82.6 [74.2–665] | 46.9 [31.2–78.1] | 52.7 [34.4–98.8] | 3340 [3320–3388] | 9.00 [9.00–10.0] | 13556 [13544–13772] |
| net-winsock | 160 [73.1–703] | 31.2 [31.2–46.9] | 22.0 [19.7–43.1] | 1740 [1704–1824] | 8.00 | 8812 [8792–9652] |
| net-s | 105 [53.4–522] | 46.9 [31.2–109] | 60.7 [30.5–85.3] | 3320 [3308–3396] | 9.00 [9.00–10.0] | 13572 [13512–14256] |
| net-z | 132 [99.9–690] | 62.5 [31.2–93.8] | 70.8 [61.0–101] | 3376 [3316–3380] | 10.0 [9.00–10.0] | 13560 [13512–14224] |
| net-s-winsock | 74.7 [31.0–905] | 31.2 [15.6–62.5] | 23.6 [9.95–34.2] | 1708 [1692–1808] | 8.00 | 8832 [8816–9400] |
| net-z-winsock | 66.5 [49.5–624] | 31.2 [0.00–109] | 22.8 [17.0–36.7] | 1700 [1684–1816] | 8.00 | 8824 [8784–9576] |
| reqwest | 268 [92.1–1096] | 62.5 [46.9–93.8] | 59.3 [51.8–184] | 2596 [2584–2620] | 22.0 | 9456 [9448–11208] |
| reqwest-native | 264 [87.5–493] | 46.9 [46.9–78.1] | 63.0 [38.9–117] | 3872 [3852–3880] | 23.0 | 12108 [12096–12460] |
| hyper | 476 [63.3–814] | 46.9 [46.9–141] | 67.5 [34.6–318] | 2480 [2456–2488] | 22.0 | 8712 [8692–10260] |
| ureq | 159 [60.9–552] | 31.2 [15.6–46.9] | 17.4 [9.50–35.0] | 1840 [1820–1864] | 4.00 | 8424 [8400–9184] |
| bun | 58.5 [21.4–221] | 46.9 [15.6–141] | 27.6 [6.30–57.4] | 104084 [103444–106092] | 16.0 [16.0–17.0] | 27124 [27044–27748] |
| node | 505 [248–1580] | 438 [219–531] | 334 [156–1019] | 66220 [65808–66504] | 16.0 | 66728 [66576–67104] |

### agent_turn (median [min–max])

| system | added_ms | cpu_ms | cswitch | jit_p50_us | jit_p99_us | lag_max_us | lag_p50_us | lag_p99_us | mcycles |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 1.84 [1.74–2.20] | 31.2 [0.00–46.9] | 381 [358–420] | 151 [87.0–181] | 637 [334–1055] | 1389 [781–1798] | 280 [184–337] | 756 [471–1241] | 85.0 [75.5–103] |
| net-winsock | 1.37 [1.06–1.75] | 15.6 [0.00–46.9] | 573 [529–590] | 153 [134–182] | 915 [309–2094] | 2190 [461–3756] | 274 [241–346] | 1070 [428–2170] | 71.0 [59.3–79.1] |
| net-s | 1.51 [1.16–1.85] | 0.00 [0.00–15.6] | 387 [340–423] | 118 [88.0–178] | 406 [207–1157] | 832 [373–1688] | 242 [219–311] | 558 [361–1248] | 81.1 [75.7–106] |
| net-z | 1.65 [1.18–2.55] | 31.2 [0.00–203] | 435 [349–465] | 164 [148–238] | 694 [298–833] | 1152 [439–1324] | 350 [283–456] | 899 [433–1051] | 104 [81.1–135] |
| net-s-winsock | 1.48 [1.16–1.94] | 15.6 [0.00–15.6] | 554 [522–571] | 139 [94.0–161] | 730 [420–2716] | 2193 [724–12041] | 220 [205–320] | 823 [551–2782] | 55.6 [50.6–78.3] |
| net-z-winsock | 1.41 [1.01–1.65] | 0.00 [0.00–15.6] | 559 [525–571] | 131 [110–141] | 544 [312–899] | 1030 [543–1403] | 252 [216–306] | 715 [483–974] | 64.2 [55.9–76.0] |
| reqwest | 1.27 [1.06–1.93] | 15.6 [0.00–62.5] | 653 [546–725] | 136 [66.0–161] | 642 [237–1477] | 904 [406–5685] | 267 [166–301] | 748 [337–1635] | 94.8 [57.2–114] |
| reqwest-native | 1.62 [1.38–1.99] | 46.9 [0.00–62.5] | 678 [671–703] | 144 [89.0–189] | 500 [305–1074] | 1079 [414–2612] | 267 [176–334] | 660 [392–1161] | 107 [84.2–130] |
| hyper | 1.58 [0.94–1.99] | 31.2 [0.00–109] | 636 [595–707] | 130 [84.0–171] | 519 [302–670] | 800 [578–1509] | 231 [217–329] | 661 [406–828] | 84.5 [80.5–110] |
| ureq | 4.46 [2.73–7.21] | 31.2 [0.00–62.5] | 2.00 | 116 [68.0–145] | 373 [235–403] | 562 [391–707] | 233 [163–261] | 478 [315–531] | 49.2 [41.4–57.4] |
| bun | 1.69 [1.17–8.16] | 31.2 [0.00–62.5] | 629 [534–1084] | 315 [73.8–3979] | 4913 [338–13396] | 5591 [203–18308] | 343 [-281–3306] | 4992 [-16.0–12724] | 154 [101–292] |
| node | 9.53 [4.31–18.1] | 109 [31.2–281] | 224 [217–235] | 271 [214–277] | 1327 [838–3982] | -933 [-12708–3051] | -3596 [-13536–-2033] | -1864 [-12976–1735] | 401 [236–426] |

### agent_warm (median [min–max])

| system | added_ms | cpu_ms_turn | cswitch_turn | mcycles_turn |
|---|---:|---:|---:|---:|
| net | 1.63 [1.05–1.79] | 23.4 [0.00–46.9] | 389 [352–434] | 87.7 [49.4–105] |
| net-winsock | 1.48 [1.25–1.75] | 15.6 [0.00–78.1] | 553 [526–588] | 64.5 [61.8–77.1] |
| net-s | 1.42 [1.00–1.68] | 23.4 [15.6–39.1] | 386 [352–456] | 83.9 [78.7–109] |
| net-z | 1.63 [1.12–2.43] | 31.2 [0.00–102] | 362 [356–413] | 89.9 [80.7–130] |
| net-s-winsock | 1.27 [1.17–1.67] | 7.81 [0.00–23.4] | 561 [532–598] | 62.9 [53.8–71.5] |
| net-z-winsock | 1.34 [1.13–1.50] | 7.81 [0.00–7.81] | 560 [528–594] | 67.7 [53.4–83.1] |
| reqwest | 1.28 [1.18–1.35] | 7.81 [0.00–15.6] | 656 [595–774] | 90.3 [73.4–114] |
| reqwest-native | 1.47 [1.02–1.90] | 39.1 [0.00–70.3] | 694 [668–713] | 105 [81.8–131] |
| hyper | 1.40 [1.29–1.57] | 31.2 [7.81–54.7] | 685 [589–706] | 105 [85.3–115] |
| ureq | 2.65 [1.67–3.31] | 7.81 [0.00–31.2] | 1.50 [1.50–2.00] | 43.3 [38.5–55.0] |
| bun | 1.51 [0.65–7.52] | 23.4 [7.81–141] | 614 [530–810] | 154 [92.0–273] |
| node | 12.0 [4.30–22.1] | 62.5 [54.7–172] | 266 [258–270] | 413 [132–432] |

### agent_idle (median [min–max])

| system | cpu_ms | handles | mcycles | private_kb | private_ws_kb | threads | wakeups_s | ws_kb |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 0.00 | 366 [362–367] | 1.61 [1.50–2.35] | 3332 [3260–3432] | 2788 [2700–2876] | 9.00 [8.00–9.00] | 0.45 [0.45–0.60] | 13660 [13500–13708] |
| net-winsock | 0.00 | 163 [163–169] | 2.49 [1.69–2.80] | 1804 [1788–1912] | 1240 [1232–1292] | 8.00 [7.00–10.0] | 0.35 [0.35–0.55] | 8824 [8808–9704] |
| net-s | 0.00 | 365 [362–371] | 1.67 [1.28–1.88] | 3336 [3200–3356] | 2768 [2672–2808] | 9.00 [7.00–10.0] | 0.50 [0.45–0.60] | 13588 [13452–14208] |
| net-z | 0.00 | 367 [364–370] | 2.02 [0.85–4.13] | 3416 [3352–3444] | 2848 [2696–2868] | 9.00 [9.00–10.0] | 0.55 [0.45–3.03] | 13644 [13480–14216] |
| net-s-winsock | 0.00 [0.00–15.6] | 163 [163–169] | 2.45 [1.39–5.11] | 1780 [1708–1908] | 1236 [1232–1312] | 7.00 [7.00–10.0] | 0.50 [0.40–3.97] | 8852 [8824–9652] |
| net-z-winsock | 0.00 [0.00–15.6] | 163 [161–169] | 1.96 [1.53–3.23] | 1768 [1748–1920] | 1244 [1200–1308] | 7.00 [7.00–10.0] | 0.35 [0.35–0.45] | 8832 [8788–9632] |
| reqwest | 0.00 | 133 [131–133] | 1.99 [1.55–3.81] | 2612 [2540–2624] | 1692 [1644–1724] | 23.0 [20.0–23.0] | 0.50 [0.50–0.74] | 9508 [9472–11180] |
| reqwest-native | 0.00 | 310 | 1.73 [1.42–2.58] | 4056 [4028–4080] | 3004 [2992–3024] | 24.0 [23.0–24.0] | 0.50 [0.50–0.69] | 12244 [12228–12600] |
| hyper | 0.00 | 129 [127–131] | 2.17 [1.72–3.17] | 2420 [2396–2532] | 1568 [1544–1624] | 20.0 [20.0–23.0] | 0.64 [0.45–0.64] | 8768 [8696–10244] |
| ureq | 0.00 | 112 | 1.74 [0.99–1.86] | 1848 [1828–1924] | 1496 [1468–1520] | 5.00 [3.00–6.00] | 0.35 [0.30–0.50] | 8460 [8436–9232] |
| bun | 15.6 [0.00–46.9] | 110 | 96.0 [72.9–119] | 95988 [95148–97356] | 10632 [10472–10656] | 12.0 [12.0–13.0] | 50.1 [38.3–122] | 27752 [27588–30204] |
| node | 78.1 [15.6–93.8] | 233 [232–234] | 176 [104–288] | 61584 [60688–62936] | 21512 [21088–21952] | 15.0 [15.0–16.0] | 6.05 [4.51–10.2] | 63412 [62988–63868] |

### agent_mixed (median [min–max])

| system | added_ms | cpu_ms | jit_p50_us | jit_p99_us | lag_max_us | lag_p50_us | lag_p99_us | tool_max_ms | tool_p50_ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 3.04 [2.36–5.43] | 31.2 [15.6–93.8] | 136 [129–200] | 484 [325–5251] | 792 [436–21024] | 277 [221–344] | 632 [393–5395] | 13.3 [7.05–17.6] | 8.17 [5.12–10.2] |
| net-winsock | 1.52 [0.71–2.06] | 31.2 [0.00–78.1] | 158 [127–218] | 421 [288–1120] | 1502 [559–1882] | 286 [228–362] | 472 [398–1289] | 12.7 [6.82–19.3] | 11.7 [6.34–18.5] |
| net-s | 4.83 [1.93–10.2] | 46.9 [0.00–62.5] | 126 [104–221] | 3816 [1593–7587] | 17659 [3805–23601] | 289 [239–341] | 3960 [1713–7780] | 11.3 [6.42–15.1] | 9.03 [6.07–10.9] |
| net-z | 2.85 [1.69–5.73] | 31.2 [15.6–125] | 159 [114–187] | 631 [486–967] | 3677 [874–8844] | 301 [213–386] | 716 [632–1166] | 16.9 [5.20–26.3] | 9.48 [3.73–11.9] |
| net-s-winsock | 1.58 [1.14–1.65] | 31.2 [0.00–78.1] | 131 [101–168] | 372 [251–1578] | 818 [491–8766] | 270 [224–297] | 528 [374–1680] | 10.1 [7.56–17.7] | 9.62 [6.45–13.0] |
| net-z-winsock | 1.50 [1.12–1.97] | 31.2 [15.6–46.9] | 153 [103–187] | 369 [301–935] | 957 [428–6595] | 264 [188–344] | 476 [424–1102] | 17.1 [10.8–22.7] | 11.2 [7.53–17.8] |
| reqwest | 1.45 [1.30–2.27] | 31.2 [15.6–125] | 128 [92.0–212] | 780 [493–15690] | 1912 [998–29263] | 214 [154–353] | 921 [644–15776] | 16.6 [7.15–37.6] | 16.1 [6.98–36.6] |
| reqwest-native | 1.65 [0.88–2.15] | 15.6 [0.00–109] | 130 [72.0–169] | 452 [376–6879] | 1545 [1072–8050] | 261 [186–275] | 549 [490–7021] | 32.1 [23.9–39.9] | 31.1 [23.2–38.3] |
| hyper | 1.81 [1.12–2.01] | 31.2 [0.00–109] | 163 [134–214] | 711 [368–786] | 922 [502–4125] | 307 [221–338] | 852 [477–910] | 10.6 [5.26–14.3] | 10.5 [5.16–13.5] |
| ureq | 5.91 [4.72–7.77] | 0.00 [0.00–31.2] | 103 [95.0–146] | 688 [392–803] | 916 [616–1174] | 210 [167–243] | 752 [524–878] | 7.80 [2.80–27.5] | 7.16 [2.75–21.9] |
| bun | 3.40 [1.16–32.7] | 46.9 [15.6–109] | 235 [93.8–1221] | 2958 [521–14699] | 9782 [734–29647] | 74.5 [-518–1290] | 2452 [502–13826] | 12.1 [6.32–37.8] | 11.4 [5.79–35.3] |
| node | 10.5 [7.62–20.0] | 78.1 [62.5–78.1] | 139 [105–397] | 1191 [848–7130] | -422 [-8586–5580] | -3974 [-14100–-2069] | -3232 [-13168–4632] | 21.0 [14.5–32.2] | 18.8 [13.1–28.9] |

### agent_stale (median [min–max])

| system | added_ms | conns_closed | jit_p50_us | jit_p99_us | lag_max_us | lag_p50_us | lag_p99_us | ok |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 12.3 [7.77–35.2] | 7.00 | 154 [96.0–165] | 358 [327–1047] | 567 [460–3343] | 262 [255–339] | 490 [445–1183] | 1.00 |
| net-winsock | 7.62 [4.58–11.0] | 7.00 | 132 [107–194] | 336 [296–685] | 498 [432–1012] | 253 [221–352] | 482 [400–843] | 1.00 |
| net-s | 12.7 [6.96–30.5] | 7.00 | 129 [107–197] | 759 [307–2211] | 1129 [517–2888] | 292 [259–320] | 950 [437–2319] | 1.00 |
| net-z | 8.37 [3.83–11.2] | 7.00 | 134 [98.0–206] | 726 [298–2014] | 1262 [549–3418] | 263 [214–407] | 927 [423–2129] | 1.00 |
| net-s-winsock | 12.2 [7.16–20.0] | 7.00 | 135 [80.0–256] | 393 [209–967] | 519 [359–1105] | 249 [197–345] | 495 [326–1056] | 1.00 |
| net-z-winsock | 8.57 [6.41–23.4] | 7.00 | 148 [113–198] | 547 [347–2049] | 1705 [725–23340] | 260 [201–356] | 705 [459–2122] | 1.00 |
| reqwest | 6.92 [2.13–18.3] | 7.00 | 111 [68.0–191] | 415 [291–1454] | 535 [367–1853] | 199 [143–353] | 533 [364–1616] | 1.00 |
| reqwest-native | 8.06 [7.81–13.3] | 7.00 | 145 [106–166] | 807 [417–1041] | 952 [519–1880] | 254 [212–291] | 948 [505–1185] | 1.00 |
| hyper | 6.37 [4.99–22.1] | 7.00 | 133 [107–204] | 832 [456–1170] | 1413 [1017–1519] | 285 [172–364] | 992 [608–1254] | 1.00 |
| ureq | 7.33 [5.11–16.6] | 7.00 | 123 [52.0–158] | 452 [341–1113] | 844 [554–1683] | 226 [120–250] | 579 [409–1182] | 1.00 |
| bun | 7.04 [2.89–17.6] | 7.00 | 184 [80.0–1161] | 4916 [389–13423] | 6484 [392–15406] | 33.2 [-267–1069] | 4824 [266–12595] | 1.00 |
| node | 8.45 [5.55–10.6] | 7.00 | 107 [93.2–258] | 626 [553–921] | -3435 [-13572–-1543] | -4006 [-14113–-2250] | -3487 [-13609–-1586] | 1.00 |

### agent_mem (median [min–max])

| system | end_handles | end_private_kb | end_threads | max_threads | peak_ws_kb |
|---|---:|---:|---:|---:|---:|
| net | 374 [369–377] | 3996 [3900–4216] | 11.0 [10.0–11.0] | 11.0 [10.0–11.0] | 14200 [14056–14428] |
| net-winsock | 175 [171–185] | 2124 [2040–2348] | 11.0 [9.00–14.0] | 11.0 [9.00–14.0] | 9468 [9212–10268] |
| net-s | 372 [369–383] | 3920 [3804–4264] | 11.0 [9.00–13.0] | 11.0 [9.00–13.0] | 14088 [14012–15008] |
| net-z | 376 [372–382] | 4052 [3952–4320] | 12.0 [11.0–13.0] | 12.0 [11.0–13.0] | 14260 [14072–14988] |
| net-s-winsock | 179 [175–183] | 2212 [2084–2412] | 12.0 [11.0–15.0] | 12.0 [11.0–15.0] | 9536 [9348–10056] |
| net-z-winsock | 175 [171–185] | 2176 [1952–2668] | 10.0 [9.00–14.0] | 10.0 [9.00–14.0] | 9300 [9240–10196] |
| reqwest | 151 [147–155] | 3264 [3096–3380] | 29.0 [26.0–29.0] | 29.0 [26.0–29.0] | 10052 [9996–11728] |
| reqwest-native | 346 [342–350] | 4880 [4712–5060] | 30.0 [29.0–30.0] | 30.0 [29.0–30.0] | 12896 [12836–13208] |
| hyper | 145 [143–147] | 3088 [2992–3176] | 26.0 [26.0–29.0] | 26.0 [26.0–29.0] | 9276 [9228–10744] |
| ureq | 112 | 2244 [1964–2668] | 5.00 [3.00–6.00] | 5.00 [5.00–6.00] | 12192 [12156–13052] |
| bun | 111 | 98592 [97888–100800] | 13.0 [13.0–14.0] | 16.0 [16.0–17.0] | 32232 [32076–32960] |
| node | 238 [237–239] | 65144 [64912–66136] | 15.0 [15.0–16.0] | 16.0 | 71548 [71276–71676] |

### agent_soak (median [min–max])

| system | cpu_ms_turn | end_private_kb | failures | handle_growth | handles_100turns | private_b_turn | private_growth_kb | rising_frac | thread_growth | wall_s | ws_b_turn | ws_cycles |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 1.55 [1.50–1.55] | 5808 [5056–5808] | 0.00 | 0.00 | 0.03 [0.01–0.03] | 1950 [578–1950] | 1568 [504–1568] | 0.41 [0.38–0.41] | 0.00 | 26.9 [26.9–26.9] | 1310 [515–1310] | 25.0 |
| net-winsock | 1.42 [1.16–1.42] | 3480 [3284–3480] | 0.00 | 7.00 [3.00–7.00] | 0.97 [0.39–0.97] | 1161 [740–1161] | 1280 [680–1280] | 0.33 [0.20–0.33] | 2.00 [1.00–2.00] | 26.9 [26.8–26.9] | 916 [746–916] | 25.0 |
| net-s | 1.56 [1.47–1.56] | 5776 [5444–5776] | 0.00 | 0.00 [-1.00–0.00] | 0.02 [0.01–0.02] | 1661 [1595–1661] | 1832 [1340–1832] | 0.37 [0.33–0.37] | 0.00 | 26.9 [26.9–26.9] | 1120 [967–1120] | 25.0 |
| net-z | 1.72 [1.34–1.72] | 6404 [5792–6404] | 0.00 | -4.00 [-7.00–-4.00] | 0.03 [-0.03–0.03] | 2551 [1773–2551] | 2300 [1436–2300] | 0.42 [0.33–0.42] | 0.00 | 27.0 [27.0–27.0] | 1196 [967–1196] | 25.0 |
| net-s-winsock | 1.47 [1.27–1.47] | 3348 [3192–3348] | 0.00 | 7.00 [3.00–7.00] | 0.98 [0.35–0.98] | 1307 [1179–1307] | 1092 [1024–1092] | 0.34 [0.33–0.34] | 2.00 [1.00–2.00] | 27.0 [26.9–27.0] | 1034 [911–1034] | 25.0 |
| net-z-winsock | 1.09 [1.08–1.09] | 3392 [3284–3392] | 0.00 | 7.00 [3.00–7.00] | 1.25 [0.24–1.25] | 871 [629–871] | 876 [708–876] | 0.30 [0.24–0.30] | 2.00 [1.00–2.00] | 26.9 [26.9–26.9] | 761 [641–761] | 25.0 |
| reqwest | 1.62 [1.36–1.62] | 2308 [1980–2308] | 0.00 | -67.0 [-69.0–-67.0] | -0.47 [-0.48–-0.47] | 610 [145–610] | -700 [-996–-700] | 0.33 [0.23–0.33] | -23.0 | 26.5 [26.4–26.5] | 432 [213–432] | 0.00 |
| reqwest-native | 1.69 [1.56–1.69] | 3884 | 0.00 | -119 [-121–-119] | -0.76 [-0.85–-0.76] | 439 [209–439] | -524 [-560–-524] | 0.41 [0.40–0.41] | -21.0 [-24.0–-21.0] | 26.9 [26.7–26.9] | 388 [272–388] | 0.00 |
| hyper | 1.56 [1.38–1.56] | 2624 [504–2624] | 0.00 | -68.0 [-142–-68.0] | -0.46 [-0.88–-0.46] | 662 [167–662] | -352 [-2516–-352] | 0.34 [0.27–0.34] | -23.0 | 26.6 [26.5–26.6] | 698 [69.2–698] | 0.00 |
| ureq | 1.52 [1.27–1.52] | 2060 [2028–2060] | 0.00 | -33.0 | -0.24 [-0.25–-0.24] | 352 [301–352] | -104 [-144–-104] | 0.50 | -4.00 | 27.0 [26.9–27.0] | 577 [422–577] | 0.00 |
| bun | 1.98 [1.73–1.98] | 133840 [124204–133840] | 0.00 | -20.0 [-116–-20.0] | -0.41 [-1.09–-0.41] | 5861 [-7511–5861] | 15024 [2524–15024] | 0.68 [0.60–0.68] | -15.0 [-16.0–-15.0] | 27.0 [26.7–27.0] | 2043 [1929–2043] | 25.0 |
| node | 4.70 [2.52–4.70] | 70136 [67772–70136] | 0.00 | -23.0 [-29.0–-23.0] | -0.15 [-0.18–-0.15] | 16278 [12278–16278] | -24080 [-28476–-24080] | 0.63 [0.60–0.63] | -9.00 | 29.9 [27.4–29.9] | 17244 [14214–17244] | 25.0 |

### binary size of the net build variants (`netvar/`: bench-net alone, rt + net)

| build | net opt-level | winsock-transport | size KB |
|---|---|---|---:|
| bench-net-winsock | 3 | on | 757 |
| bench-net-winhttp | 3 | off | 540 |
| bench-net-s-winsock | s | on | 692 |
| bench-net-s-winhttp | s | off | 519 |
| bench-net-z-winsock | z | on | 666 |
| bench-net-z-winhttp | z | off | 507 |


### agent_soak, 4000 turns (one run each)

| system | cpu_ms_turn | end_private_kb | failures | handle_growth | handles_100turns | private_b_turn | private_growth_kb | rising_frac | thread_growth | wall_s | ws_b_turn | ws_cycles |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| net | 1.78 | 6896 | 0.00 | 0.00 | -0.12 | 648 | 2492 | 0.23 | -2.00 | 108 | 516 | 100 |
| net-winsock | 1.34 | 4600 | 0.00 | 9.00 | 0.17 | 524 | 2380 | 0.21 | 1.00 | 109 | 389 | 100 |
| net-s-winsock | 1.57 | 4864 | 0.00 | 11.0 | 0.10 | 642 | 2340 | 0.22 | 1.00 | 111 | 374 | 100 |
| reqwest | 2.04 | 2764 | 0.00 | -146 | -0.05 | 254 | -492 | 0.17 | -23.0 | 107 | 188 | 0.00 |
| ureq | 1.45 | 3612 | 0.00 | -33.0 | -0.00 | 331 | 1236 | 0.48 | -4.00 | 111 | 326 | 0.00 |


Legend (agent group): one process per run (`agent` session: cold turn, turn, 2 warm
turns, 20 s idle, mixed, stale; `agent_soak`: many fast turns), systems shuffled per run.
Server: local rustls HTTPS on `localhost` (127.0.0.1 + ::1), HTTP/1.1, self-signed (every
client skips verification). A turn = POST of a 100 KB JSON body, 200 ms server TTFT, then
1000 ~60 B SSE events in bursts of 6 every 15 ms (~2.6 s), each stamped with its send time.
`cold_ms` = process spawn → first event (no TTFT); `main_ms` the same from `main` / script
start. `added_ms` = request start → first event − TTFT (client overhead incl. body upload,
and any reconnect). `lag_*_us` = per-event client receive − server send stamp;
`jit_*_us` = lag minus the turn's smallest lag (no shared clock needed).
`cpu_ms` / `mcycles` / `cswitch` = process user+kernel CPU, CPU cycles and context switches
(per thread: switches of threads that exit between two marks, e.g. ureq's per-call
threads, are not counted) between the child's marks, read from outside (`NtQuerySystemInformation`);
`wakeups_s` = context switches per second while idle. `private_kb` = private committed
bytes ("Private Bytes" / "Commit size"), `private_ws_kb` = private working set, `ws_kb` =
working set. `agent_stale`: the server shut down every idle kept-alive connection (FIN, no
close_notify) 1 s before the turn; `ok` = that turn succeeded without the app retrying,
`conns_closed` = server connections closed (0 = the client had already dropped its pool).
`agent_soak`: 200-event turns, 4 tool GETs every 25 turns, a WebSocket open / 10 echoes /
close every 40 (where supported), stale close every 50, 2 s idle every 100; sampled every 10
turns; slopes are least-squares over turns >= 100 (`rising_frac` 1.0 = rose every interval).
