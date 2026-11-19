# net size reference and opt-level

One fixed program, `bench/netref` (own workspace, rt + net only, workspace release profile:
fat LTO, codegen-units 1, panic=abort, strip; x86_64-pc-windows-msvc, shipping build: no
`net_test_tls`, so normal certificate validation and no `accept_invalid_certs` code):

- `net-ref`: `Client::new()` (default options), HTTPS GET (`bytes`), POST upload (256 KiB
  body, `text`), streamed download (`BodyStream` chunk loop), SSE (`events()`, event type /
  id / data), WebSocket (`connect_ws`, text + binary send, recv, close). `net-ref --live`
  runs it against public endpoints; `net-ref <get> <post> <download> <sse> <wss>` against
  your own. Verified end to end on both stacks.
- `net-ref-base`: the same skeleton (argv, `rt::run`, `rt::spawn`, `rt::sleep`, formatted
  output, the 256 KiB buffer) without net. `net-ref - net-ref-base` = what linking net costs.

Rebuild: `cd bench/netref && cargo build --release [--features winsock] --config
'profile.release.package.net.opt-level="s"'` (add `-- -C link-arg=/MAP:x.map` via
`cargo rustc --bin net-ref` for a link map).

## size (bytes)

| net opt-level | other crates | stack | net-ref | net-ref-base | net delta |
|---|---|---|---:|---:|---:|
| 3 | 3 | WinHTTP (default) | **416,256** | 183,808 | 232,448 |
| "s" | 3 | WinHTTP | 391,680 | 183,808 | 207,872 |
| "z" | 3 | WinHTTP | 386,048 | 183,808 | 202,240 |
| "s" | rt, qos, http, bytes, memchr "s" | WinHTTP | 375,808 | 177,152 | 198,656 |
| "s" | everything "s" (incl. std via LTO) | WinHTTP | 350,720 | 168,960 | 181,760 |
| "z" | everything "z" | WinHTTP | 337,408 | 167,424 | 169,984 |
| 3 | program crate "s" | WinHTTP | 400,384 | 174,592 | 225,792 |
| 3 | 3 | `winsock-transport` | 676,864 | 183,808 | 493,056 |
| "s" | 3 | `winsock-transport` | 598,016 | 183,808 | 414,208 |
| "z" | 3 | `winsock-transport` | 569,856 | 183,808 | 386,048 |
| "s" | rt, qos, http, bytes, memchr "s" | `winsock-transport` | 579,072 | 177,152 | 401,920 |
| "s" | everything "s" | `winsock-transport` | 542,720 | 168,960 | 373,760 |
| "z" | everything "z" | `winsock-transport` | 501,760 | 167,424 | 334,336 |
| "s" | program crate "s" | `winsock-transport` | 560,640 | 174,592 | 386,048 |

The default (WinHTTP) build is under 500 KB at every opt-level. `winsock-transport` is over
500 KB at every opt-level, even with the whole program at "z". With fat LTO the program
crate's own opt-level matters too (net's async fns are inlined into its call sites, and
it drives the LTO pipeline): program "s" saves 16 KB (WinHTTP) / 37 KB (winsock, net "s").
`harness` itself is already `opt-level = "s"`.

## where the bytes are (`.text` by category from the /MAP; net opt-level 3)

PE sections, net-ref WinHTTP / winsock / base: `.text` 333,312 / 567,296 / 132,096;
`.rdata` 68,608 / 91,648 / 40,960; `.pdata` 7,680 / 10,752 / 4,608.

| category | base | WinHTTP | winsock | winsock "s" |
|---|---:|---:|---:|---:|
| panic + backtrace + rustc_demangle (std) | 37,814 | 35,237 | 36,333 | 36,323 |
| core::fmt + Debug/Display impls | 18,836 | 23,233 | 26,060 | 25,540 |
| rt + qos | 20,256 | 21,842 | 25,378 | 26,539 |
| std other (path, fs, thread, io) | 17,029 | 30,842 | 34,330 | 34,890 |
| program (async fns with net inlined) | 11,776 | 33,200 | 35,408 | 36,384 |
| http crate | 0 | 17,291 | 31,931 | 33,993 |
| bytes | 0 | 6,928 | 7,952 | 7,880 |
| memchr (memmem / avx2 packed pair) | 224 | 3,952 | 7,568 | 7,537 |
| net: Client / reactor / policy / error | 0 | 46,192 | 67,376 | 51,435 |
| net: WinHTTP platform (`transfer`, `ws`, `Session`, proxy) | 0 | 28,602 + 19,520 ws | 27,247 | 20,171 |
| net: altsvc (cache + disk persistence) | 0 | 16,379 | 16,112 | 12,999 |
| net: sse | 0 | 6,305 | 6,320 | 4,251 |
| net: ws (portable) | 0 | 6,592 | 12,672 | 14,988 |
| net native: h2 + hpack | 0 | – | 48,000 | 29,567 |
| net native: run / Shared / pool / tcp / h1 / ws / route | 0 | – | 120,891 | 84,166 |
| net native: tls + auth (SChannel / SSPI) | 0 | – | 13,288 | 10,998 |
| net native: inflate | 0 | – | 8,560 | 7,600 |

Biggest single symbols (winsock, 3): `native::run` task 29 KB, `net_ref::run` 29 KB (the
`send` state machine inlined into each call site), `Client::send` 24 KB, `Shared::connect`
21 KB, `h2::drive` task 14 KB, `http::header::name::StandardHeader::from_bytes` 10.9 KB,
`altsvc::persist` blocking task 6 KB, `rt::time::defer_disarm<transfer::callback>` 8.8 KB.

## performance cost of "s" / "z" vs 3 (paired, interleaved)

Same machine, other work running; each pair = the same run index, fresh process per run,
6 builds back to back (`netvar/`, loopback servers, `bench` driver with `BENCH_NETVAR=1
BENCH_RAW=...`). Ratio = variant / opt-level 3 per pair; median [IQR], n = 10. Lower is
better for cycles; higher for ops/s.

| scenario | metric | WinHTTP "s" | WinHTTP "z" | winsock "s" | winsock "z" |
|---|---|---|---|---|---|
| seq (HTTP keep-alive GET) | cycles/req | 0.972 [0.906–0.991] | 0.992 [0.964–1.237] | 0.971 [0.876–1.157] | 0.998 [0.962–1.067] |
| tls_seq | cycles/req | 0.944 [0.853–1.062] | 1.015 [0.876–1.059] | 0.906 [0.886–0.978] | 0.954 [0.881–1.062] |
| tls_handshake (fresh TLS per GET) | cycles/req | 1.058 [0.980–1.154] | 0.951 [0.870–1.054] | 1.034 [0.940–1.141] | 1.018 [0.911–1.073] |
| tls_handshake | p50 latency | 1.018 [1.005–1.075] | 0.956 [0.864–1.054] | 1.023 [1.000–1.062] | 1.012 [0.986–1.046] |
| tls_big (TLS bulk download) | MB/s | 0.992 [0.854–1.072] | 0.972 [0.818–1.251] | 0.993 [0.927–1.280] | 1.037 [0.785–1.104] |
| tls_big | cycles/op | 0.979 [0.938–1.127] | 1.039 [0.933–1.196] | 0.952 [0.879–1.015] | 0.987 [0.883–1.064] |
| tls_sse (SSE decode) | cycles/event | **1.103 [1.085–1.127]** | **1.236 [1.135–1.302]** | **1.131 [1.073–1.178]** | **1.343 [1.274–1.396]** |
| tls_sse | events/s | 0.864 [0.626–0.915] | 0.772 [0.703–0.817] | 0.868 [0.432–1.037] | 0.733 [0.402–0.869] |
| tls_ws (wss echo) | cycles/round trip | 0.968 [0.907–1.018] | 0.969 [0.885–1.027] | 1.023 [0.983–1.047] | 1.026 [0.995–1.052] |
| tls_ws | p50 RTT | 0.973 [0.917–1.022] | 0.988 [0.884–1.024] | 1.013 [0.971–1.049] | 1.015 [0.973–1.052] |

Opt-level 3 medians: WinHTTP seq 424k cycles/req, tls_handshake 3.9M cycles / 3.1 ms,
tls_big 306 MB/s, tls_sse 276 cycles/event, tls_ws 118k cycles / 45 µs RTT; winsock seq
139k, tls_handshake 1.5M / 2.3 ms, tls_big 739 MB/s, tls_sse 223 cycles/event, tls_ws 67k
/ 37 µs.

### agent workload (`BENCH_ONLY=agent`, `bench/netvar` builds)

8 sessions + 8 soak runs (300 turns) per build, builds shuffled per round, pairs = same
round; `BENCH_AGENT_IDLE_SECS=5`. Ratio vs the opt-level 3 build of the same stack,
median [IQR], n = 8. (`cpu_ms` per turn is a 15.6 ms tick count, so cycles are used where
available.)

| row | metric | WinHTTP "s" | WinHTTP "z" | winsock "s" | winsock "z" |
|---|---|---|---|---|---|
| agent_turn (cold-connection turn) | Mcycles | 0.955 [0.907–1.026] | 0.973 [0.914–1.038] | 0.664 [0.619–0.988] | 1.001 [0.821–1.239] |
| agent_warm | Mcycles/turn | 0.860 [0.803–1.010] | 1.002 [0.974–1.271] | 0.708 [0.581–0.896] | 1.023 [0.977–1.065] |
| agent_soak (200-event turns) | CPU ms/turn | 1.151 [0.981–1.377] | **1.114 [1.006–1.286]** | 0.949 [0.825–1.046] | **1.143 [1.085–1.251]** |
| agent_soak | wall s | 1.008 [1.002–1.022] | 1.008 [1.002–1.013] | 1.003 [0.995–1.005] | 1.007 [1.004–1.011] |
| agent_cold | main ms | 0.828 [0.690–1.013] | 1.230 [1.056–1.281] | 1.017 [0.950–1.119] | 1.039 [0.975–1.305] |
| agent_idle | Mcycles / 5 s | 0.986 [0.853–1.253] | 0.952 [0.694–1.481] | 1.194 [0.959–1.470] | 1.134 [0.778–1.596] |
| agent_mem | peak WS KB | 0.998 [0.983–1.000] | 0.994 [0.988–1.006] | 0.998 [0.993–1.001] | 0.997 [0.977–1.000] |

Opt-level 3 medians: WinHTTP turn 104 Mcycles, warm 100 Mcycles/turn, soak 1.43 ms
CPU/turn, cold main 44 ms; winsock 71 / 72 Mcycles, 1.04 ms/turn, 9.5 ms. (The WinHTTP
opt-level 3 column is `bench-net` from the bench workspace, the others `netvar/` builds.)

## reading

- The only effect that stands clear of the noise is the in-process byte work: SSE
  decoding costs +10–13 % cycles/event at "s" and +24–34 % at "z" (276 → ~305 / ~340
  cycles per event), and soak CPU per streamed turn is +11–14 % at "z" on both stacks
  (IQR above 1). "s" soak is +15 % on WinHTTP with an IQR spanning 1 and −5 % on winsock.
- Request/response, fresh TLS handshake, TLS bulk and WebSocket round trips show no
  measurable difference at "s" or "z": the cost is in WinHTTP / SChannel / the kernel,
  not in net's code. "z" is not slower at the TLS handshake (0.95–1.02, IQR spanning 1);
  its measured cost is SSE / streaming CPU.
- Memory is unchanged.

## recommendation

- **net: opt-level "s".** −24.6 KB (WinHTTP) / −78.8 KB (winsock) for no measurable cost
  on requests, handshakes, bulk TLS or WebSocket; the price is ~+10 % cycles in SSE
  decoding (~30 cycles/event, far below one event's network cost). Not "z": another
  −5.6 / −28 KB for +24–34 % SSE cycles and a consistent +11–14 % soak CPU/turn.
- **rt, qos, http, bytes, memchr at "s": another ~16–19 KB** (the "rt, qos, http, bytes,
  memchr" rows). The program crate's own level matters as much (16–37 KB); `harness` is
  already "s".
- **Default (WinHTTP) build: under budget at any level** (416 KB at 3, 392 KB net "s",
  376 KB net + deps "s").
- **`winsock-transport` cannot reach 500 KB by opt-level alone** (best 502 KB, everything
  "z"). Remaining big items at net "s" (`.text` bytes): native run/Shared/pool/tcp/h1/ws
  84 K, net Client/reactor/policy/error 51 K, panic + backtrace + rustc_demangle 36 K
  (std; not removable on stable, nightly `panic_immediate_abort` build-std drops it and
  much of core::fmt), http crate 34 K (`StandardHeader::from_bytes` alone 10.9 K), h2 +
  hpack 30 K, core::fmt 26 K, WinHTTP platform still linked 20 K, altsvc 13 K (+ std
  path/fs for its disk cache), tls + auth 11 K, bytes 8 K, inflate 7.6 K, memchr memmem
  7.5 K. Crate changes that would get it under 500 KB (560 KB today with net + program
  "s"): cargo features that compile out h2 (~30 K), WinHTTP when HTTP/3 is not wanted
  (~20 K + imports), Alt-Svc disk persistence (~13 K + path/fs) and decompression (~8 K);
  outlining / boxing the `send` / `connect` futures so call sites stop inlining the state
  machine (the program's async fn grows by 24 K with net).
