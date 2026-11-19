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
  machine (the program's async fn grows by 24 K with net). (Measured since: splitting
  `Client::send` into a thin async fn over `#[inline(never)]` begin / finish halves makes
  winsock `net-ref` 2 KB *larger*; not adopted.)

# compiler / linker flags, PGO, nightly build-std

Same `net-ref` programs. Built from a worktree (`D:\harness\.claude\worktrees\…`): rows
without trim-paths carry that longer source path in panic locations, ~+4 KB against the
main checkout (baseline 420,352 here vs 416,256 above). Paired perf as above, on `netvar`
builds made by a script and run with `BENCH_PREBUILT=1` (6 builds per round, one stack per
round, n = 10 micro / 8 agent). Toolchains: stable 1.100.0, nightly 2026-11-17 (LLVM 23).

## size (bytes; `net-ref`, WinHTTP / winsock-transport)

| set | WinHTTP | winsock |
|---|---:|---:|
| **stable baseline** (fat LTO, cgu 1, panic=abort, strip; O3) | 420,352 | 689,664 |
| rust-lld (`-Clinker=rust-lld`); with `/OPT:lldtailmerge` identical | 419,840 | 688,640 |
| `--remap-path-prefix` (workspace + registry) | 419,840 | 688,128 |
| `-Ctarget-cpu=x86-64-v2` / `v3` | 420,864 / 422,912 | 689,152 / 693,248 |
| `-Cforce-unwind-tables=no` | error: target requires unwind tables | |
| profile `trim-paths` | nightly only (cargo 1.100 rejects it) | |
| net 2 | 417,280 | 681,472 |
| rt, qos, http, bytes, memchr "s" (net 3) | 412,672 | 683,008 |
| net "s" | 394,752 | 608,256 |
| net + rt/qos/http/bytes/memchr "s" | 378,880 | 589,312 |
| deps + program "s", net 3 | 397,824 | 649,728 |
| **net + deps + program "s"** (the program is `harness`, already "s") | **354,304** | **552,960** |
| PGO (trained: `net-ref --live` ×3), O3 | 441,344 | 715,776 |
| PGO, net "s" | 426,496 | 687,104 |
| nightly, prebuilt std | 422,912 | 694,272 |
| `-Zlocation-detail=none` | 415,232 | 681,472 |
| `-Zfmt-debug=none` / `=shallow` | 416,768 / 420,352 | 688,128 / 692,224 |
| `-Zshare-generics=y` | 423,936 | 699,904 |
| `-Zmir-opt-level=3`, `-Zinline-mir=yes` | no change | no change |
| `-Zcross-crate-inline-threshold=never` | 421,376 | 695,296 |
| `-Zvirtual-function-elimination` | cannot build through cargo (needs `-Clto` on every crate) | |
| `-Zbuild-std=std,panic_abort` (default features) | 405,504 | 662,528 |
| … without the `backtrace` feature | 355,840 | 615,936 |
| … `backtrace-trace-only` | 355,328 | 615,936 |
| … `optimize_for_size` | 402,432 | 658,944 |
| … `windows_raw_dylib` | 405,504 | 662,528 |
| … `-Zlocation-detail=none` | 390,656 | 641,024 |
| … `-Ztrim-paths` | 403,456 | 659,456 |
| … `-Cpanic=immediate-abort` | 309,248 | 560,640 |
| **c1** = build-std without backtrace + location-detail=none + trim-paths | 343,552 | 596,480 |
| c1 + net "s" | 319,488 | 514,560 |
| c1 + net + deps "s" | 306,176 | 499,200 |
| c1 (`location-detail=file,line`) + net + deps "s" | 315,904 | 515,072 |
| c1 + deps + program "s", net 3 | 315,392 | 549,888 |
| **c1 + net + deps + program "s"** | **280,576** | **464,384** |
| c2 = c1 + immediate-abort | 309,248 | 560,128 |
| c2 + `optimize_for_size` (+ fmt-debug=shallow) | 305,664 (301,568) | 556,544 (548,864) |
| c2 + ofs + net "s" | 283,648 | 477,696 |
| c2 + ofs + net / deps / std crates "s" | 260,096 | 443,392 |
| c2 + ofs + net / deps / std / program "s" | 232,960 | 408,064 |
| nightly PGO: c1, O3 | 324,608 | 565,248 |
| nightly PGO: c1 + net + deps "s" | 308,736 | 512,000 |
| nightly PGO: c2 + net / deps / std "s" | 291,328 | 528,896 |

- The linker is already at its best: rustc passes `/OPT:REF,ICF` to link.exe; lld and its
  tail merge save 0.5–1 KB. CPU levels do nothing for size.
- PGO **grows** the binary when std is prebuilt (+21 / +26 KB at O3, +32 / +79 KB at net
  "s"): trained code is optimized for speed, and untrained code is not shrunk below its
  opt-level. With build-std (std profiled too) PGO at O3 shrinks cold code (c1 343 → 325 KB /
  596 → 565 KB), but still loses to opt-level "s".
- std is the big nightly lever: its `backtrace` feature is ~50 KB (symbolization a stripped
  binary cannot use anyway); panic messages + location + fmt plumbing another ~45–55 KB
  (immediate-abort); locations alone 7–15 KB.
- Only net's opt-level gets winsock-transport under 500 KB, even with nightly std: net at 3
  stays at 550 KB with everything else nightly and "s".

## panic behaviour (a deliberate index out of bounds, release profile)

- stable: `thread 'main' (id) panicked at src\main.rs:4:14:` + message, then abort.
- c1: `thread 'main' (id) panicked at <redacted>:0:0:` + the full message; `RUST_BACKTRACE=1`
  adds nothing (no backtrace support). Panic hooks still run.
- c2 (immediate-abort): no output, `ud2` → STATUS_ILLEGAL_INSTRUCTION; hooks never run.

## performance (paired ratio vs the stable O3 baseline of the same stack; median [IQR])

Builds: **stable s** = net + rt/qos/http/bytes/memchr "s"; **stable PGO** = O3 + PGO (trained
with the bench driver: the agent workload plus cold/seq/conc/big/tls_*/ws micro scenarios, not
tls_sse / tls_handshake); **c1 s** = c1 + net/deps "s"; **c2 s** = c2 + ofs + net/deps/std
"s"; **c1 PGO** = nightly c1 at O3 + PGO.

WinHTTP:

| metric | stable s | stable PGO | c1 s | c2 s | c1 PGO |
|---|---|---|---|---|---|
| tls_sse cycles/event | 1.051 [0.918–1.078] | 0.994 [0.834–1.040] | 1.067 [1.017–1.128] | 1.028 [0.936–1.119] | 0.999 [0.850–1.129] |
| tls_sse events/s | 0.870 [0.821–0.939] | 1.027 [0.978–1.143] | 0.840 [0.791–0.870] | 0.840 [0.787–0.900] | 0.945 [0.855–1.137] |
| tls_seq cycles/req | 0.976 [0.914–1.028] | 0.939 [0.887–0.995] | 0.996 [0.877–1.029] | 0.969 [0.911–1.072] | 0.897 [0.818–0.984] |
| tls_handshake cycles | 0.932 [0.836–0.984] | 0.981 [0.825–1.034] | 0.944 [0.847–1.004] | 0.953 [0.862–1.026] | 0.923 [0.837–1.016] |
| tls_ws cycles/rt | 1.024 [0.929–1.052] | 0.987 [0.911–1.016] | 0.996 [0.922–1.022] | 1.046 [0.995–1.110] | 1.013 [0.958–1.164] |
| agent_turn Mcycles | 0.953 [0.917–1.048] | 0.972 [0.906–1.119] | 1.033 [0.933–1.257] | 1.013 [0.865–1.126] | 0.893 [0.860–0.961] |
| agent_warm Mcycles/turn | 0.988 [0.947–1.190] | 0.936 [0.784–1.026] | 1.069 [0.916–1.200] | 0.973 [0.824–1.160] | 0.966 [0.953–1.116] |
| agent_soak CPU ms/turn | 0.999 [0.921–1.089] | 1.146 [0.866–1.198] | 1.038 [0.859–1.087] | 1.040 [0.961–1.202] | 1.017 [0.831–1.306] |
| agent_cold main ms | 0.968 [0.887–1.128] | 1.083 [0.911–1.455] | 0.989 [0.786–1.072] | 0.996 [0.925–1.054] | 0.982 [0.823–1.193] |
| idle / peak WS KB | 0.997 / 0.999 | 0.999 / 0.999 | 0.994 / 0.995 | 0.992 / 0.994 | 0.992 / 0.996 |

winsock-transport:

| metric | stable s | stable PGO | c1 s | c2 s | c1 PGO |
|---|---|---|---|---|---|
| tls_sse cycles/event | 1.202 [1.165–1.294] | 1.160 [0.962–1.215] | 1.108 [0.971–1.198] | 1.121 [1.098–1.131] | 1.089 [1.019–1.176] |
| seq cycles/req | 1.013 [0.989–1.055] | **0.928 [0.925–0.945]** | 1.040 [1.008–1.101] | 1.016 [0.993–1.106] | 0.943 [0.920–1.090] |
| tls_seq cycles/req | 1.030 [0.992–1.042] | **0.931 [0.918–0.975]** | 1.038 [0.972–1.075] | 1.005 [0.960–1.116] | **0.935 [0.902–0.940]** |
| tls_handshake cycles | 1.057 [1.032–1.094] | 1.037 [1.002–1.086] | 1.028 [0.999–1.057] | 1.013 [0.984–1.046] | 1.001 [0.972–1.027] |
| tls_ws cycles/rt | 1.002 [0.987–1.012] | **0.931 [0.901–0.955]** | 0.990 [0.974–1.016] | 0.980 [0.970–1.017] | **0.927 [0.914–0.959]** |
| agent_turn Mcycles | 1.134 [0.990–1.202] | 0.943 [0.848–1.074] | 1.050 [0.980–1.131] | 0.960 [0.914–1.040] | 0.855 [0.807–0.981] |
| agent_warm Mcycles/turn | 1.087 [0.983–1.363] | 0.819 [0.686–1.200] | 0.926 [0.894–1.214] | 1.101 [0.808–1.330] | 0.922 [0.818–1.076] |
| agent_soak CPU ms/turn | 1.191 [1.044–1.284] | 0.957 [0.887–1.284] | 1.153 [1.033–1.380] | 1.196 [0.990–1.326] | 1.109 [0.990–1.247] |
| idle / peak WS KB | 1.003 / 1.002 | 0.996 / 0.993 | 0.998 / 0.994 | 0.988 / 0.988 | 0.994 / 0.991 |

Idle Mcycles and wakeups, threads, handles, soak growth and failures (0) do not differ in any
build; smaller images save 0.3–1.2 % working set. Winsock `agent_cold` is ~1,025 ms in all six
builds (see below), so it carries no flag signal.

- WinHTTP: only SSE events/s moves (−13–16 % for every "s" build; cycles/event +3–7 %); turn,
  soak, cold start and memory are flat. PGO buys nothing measurable.
- winsock: "s" costs +11–20 % cycles per SSE event and +15–20 % soak CPU per turn (our own h1 /
  TLS record / SSE code is the CPU); PGO saves ~7 % cycles on request and WebSocket round
  trips and keeps SSE / soak near the O3 baseline.
- Nightly std (c1 / c2) costs no CPU of its own: c1 s / c2 s track stable s.

## recommendation

| | stable only | nightly (release builds only) |
|---|---|---|
| set | net + rt/qos/http/bytes/memchr "s" (`harness` already "s"); link.exe; no PGO | c1 (build-std `panic-unwind` only, `-Zlocation-detail=none`, `-Ztrim-paths`) + the same "s" overrides |
| WinHTTP size | 354 KB (−66 KB, −16 %) | 281 KB (−140 KB, −33 %) |
| winsock size | 553 KB (−137 KB): **over 500 KB** | 464 KB (−225 KB): **under 500 KB**, 36 KB margin |
| WinHTTP perf | SSE events/s −13 %, all else flat | same |
| winsock perf | SSE +11–20 % cycles/event, soak +15–20 % CPU/turn | same |
| diagnostics | unchanged | panic message kept, location `<redacted>`, no backtrace (already unsymbolized: stripped) |

- Reject PGO on both tracks: it grows the binary (stable +21–79 KB, nightly "s" +13–85 KB) and
  pays only on winsock request / WebSocket paths (~7 %), the least important for an agent. It
  also needs an instrumented training run against fixtures per release and target, and the
  profile drifts with every source change.
- Reject immediate-abort (c2) unless size becomes binding: −48–56 KB more, but a panic becomes a
  silent illegal-instruction crash with no hook. Reject `-Zfmt-debug`: it changes `{:?}` output
  (derived Debug of `WsMessage` is in a protocol-error message; callers log `NetError` with
  `{:?}`) for 4–8 KB. std `optimize_for_size` is worth 3–4 KB.
- Reject rust-lld, target-cpu, share-generics, mir-opt / inline-mir and cross-crate-inline: no
  size win. `--remap-path-prefix` is ~1 KB and needs per-machine absolute paths; nightly
  `-Ztrim-paths` does it portably.
- Nightly practicality: pin a dated nightly for the release job only (`cargo +nightly-YYYY-MM-DD
  build --release -Zbuild-std=std,panic_abort -Zbuild-std-features=panic-unwind -Ztrim-paths
  --target …`, RUSTFLAGS `-Zlocation-detail=none`, profile `trim-paths`); keep stable for
  development and CI gates and run the gates once per pin. `cargo check -Zbuild-std` of net /
  rt / qos passes for aarch64-linux-android, aarch64-apple-darwin, aarch64-apple-ios,
  x86_64-unknown-linux-gnu and aarch64-pc-windows-msvc (linking not exercised here). These
  flags have moved before (`panic_immediate_abort` became `-Cpanic=immediate-abort`), so each
  pin bump needs a size and panic-output check. Only winsock-transport needs nightly to meet
  the budget; the default WinHTTP build is under 500 KB on stable.

## found on the way

- (fixed in 5da7e3a: the wait now follows the round trip, 100 ms on loopback) winsock-transport cold start was ~1.02 s to the first event in every build: the agent turn's
  first upload (100 KiB) to loopback takes the `Expect: 100-continue` path (first upload over
  64 KiB to an origin autologon would answer) and the bench server never sends 100, so the 1 s
  continue bound runs out. A local model server (llama.cpp, Ollama) on loopback is the same
  case. WinHTTP is unaffected (36 ms).
