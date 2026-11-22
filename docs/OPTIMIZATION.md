# Optimization playbook

Every lever we have tried or want to try for the release binary, by OS, with
its status and the numbers behind it. Priorities: RAM (RSS), idle CPU, startup,
binary size, then throughput; compile time is expendable. Open choices with a
cost on both sides live in [DECISIONS.md](DECISIONS.md).

**Hill-climbing rule:** one lever per step, on top of the current default;
measure size with `scripts/size-report.sh`, CPU with paired, interleaved runs
(`bench/`, `BENCH_BASE=dir`: the pairs table says what the runs resolve, two
standard errors of the median ratio, and calls anything smaller `~`), RSS on
an idle REPL. Record the result here, then keep or revert.

The bench's own noise, measured with a same-binary control (bench-rt against
a copy of itself, 10 runs, cycles/op): it was ±9–17% on the rt group until
four fixes (2026-11-21): the rt scenarios repeat their round for at least a
second (`blocking` was one ~5 ms round); children run on the fastest core
class of a hybrid CPU (`BENCH_ALL_CORES=1` opts out: pingpong spread 3.6 →
0.4%, blocking 11.5 → 6.6%); paired runs alternate which side goes first (the
second process ran ~13% slower on `blocking` in every run); and the pairs
table reports its resolution. Now, at 10 runs: spawn and pingpong resolve
±0.5%, blocking and timers ±8%, fanout ±17%. fanout is rt's own bimodality,
not the bench's: within one process its rounds sit at ~850, ~1,100 or ~335
cycles/op depending on how many consumers contend for the lane lock (see
"The rt lanes" below). A later A/A run (same binary twice, 10 runs, other
agents' builds on the machine) resolved spawn ±1.2%, pingpong ±3.4%, cpu
±1.4%, blocking ±10%, timers ±14%, fanout ±23%; net seq ±4% (Winsock
±1.6%), conc ±3–4%, TLS handshakes ±11–20%: re-run an A/A beside any
paired run instead of trusting these.

## Lanes

| Command | Toolchain | What | harness.exe (Windows) |
|---|---|---|---:|
| `mise run build` | stable | default release | 497 KiB (508,416 bytes at c1abbd4, 2026-11-22; the rows below 2026-11-20, at 522 KB) |
| `mise run build-pgo` | stable | + PGO (`scripts/pgo.sh`) | 555 KB (2026-11-20); 664,576 bytes once the trainer typed at the REPL in a terminal (2026-11-22: the line editor is hot now, so PGO optimizes it for speed; not timed again) |
| `mise run build-min` | nightly | std rebuilt, `-Zlocation-detail=none` | 442,880 bytes (2026-11-22, stable 508,928 then; 431 KB with `optimize_for_size`, 2026-11-20) |
| `mise run build-min-pgo` | nightly | build-min + PGO | 460 KB |

Stable is what ships. The nightly and PGO lanes stay buildable so either can
become the default without rework (see DECISIONS.md §2, §4).

`build-min` dropped `-Zbuild-std-features=optimize_for_size`: on nightly
1.102.0 (2026-11-19) std itself fails to compile with it for Windows (`os::windows::net` imports `bind`, `connect`, `listen`, … that the
feature leaves out). Without that feature (`-Zbuild-std=std,panic_abort
-Zlocation-detail=none`), 2026-11-21: default 459,264 bytes (−64.5 KB vs
stable: `.rdata` −29 KB, mostly the EH tables and panic locations; `.text`
−34.5 KB), Winsock 824,832 (−89 KB); `-Zfmt-debug=none` would take 5 KB more
(rejected, DECISIONS.md §2). Plain nightly without `build-std`: −512 B.

## Measured state (Windows 11, 2026-11-21)

Idle REPL = stdin piped, sampled after 1 s and again 5 s later; medians of 7
runs, both builds interleaved. Agent rows: `BENCH_ONLY=agent
BENCH_AGENT_ONLY=net,net-winsock`, 5 sessions + 2 soaks of 1,000 turns
(children on the fastest core class, see the bench noise note above).

| Metric | default (WinHTTP) | `--features winsock` |
|---|---:|---:|
| harness.exe, stable | 500,224 bytes when measured (508,416 at c1abbd4, 2026-11-22; 523,776 before the own grapheme table, 524,800 before `/NOCOFFGRPINFO`) | 872,448 bytes when measured (887,808 at c1abbd4; 896,512 before the grapheme table, 914,944 before `/NOCOFFGRPINFO` and `VecMap`) |
| idle REPL: working set / private | 3.9 MB / 0.7 MB | 3.9 MB / 0.7 MB (was 4.6 / 0.9 before the delay-loads) |
| idle REPL: CPU / context switches over 5 s / threads | 0 ms / ≤ 1 / 4 | 0 ms / ≤ 1 / 4 |
| modules loaded while idle | 6 (exe, ntdll, kernel32, kernelbase, ucrtbase, vcruntime140) | the same 6 (was 11) |
| `--help` / `--version` | ≈ process creation: 4.6 ms quiet, ~7 ms under load | the same (was +0.9 ms) |
| idle interactive console with the @-mention index: working set / private (2026-11-20) | 4.2 MB / 0.9 MB | — |
| agent session: cold first event, ms from spawn / from `main` | 69 / 35 | 162 / 122\* |
| agent warm turn: Mcycles / context switches / client-added ms | 66 / 369 / 1.6 | 46 / 574 / 1.3 |
| agent turn event lag p50 / p99 µs | 239 / 1,127 | 188 / 332 |
| agent idle (20 s): Mcycles / wakeups/s / private / handles | 3.4 / 0.89 / 3.2 MB / 366 | 1.4 / 0.30 / 1.8 MB / 186 |
| 1,000-turn soak: private B/turn / handles per 100 turns / end private | 739 / 0.02 / 3.8 MB | 217 / −1.1 / 0.8 MB |
| stale pooled connection after a server FIN | ok (no app retry) | ok |

\* The Winsock build waits up to 100 ms for `100 Continue` before the first
large upload to an origin that may ask for Windows credentials, and the
bench's `localhost` server counts as intranet (DECISIONS.md §3).

## In place (all OSes unless noted)

| Lever | Effect (measured) | Where |
|---|---|---|
| fat LTO, codegen-units 1, panic = abort, strip | baseline | `Cargo.toml` |
| opt-level layout: `"z"` default, 3 on the data path, `"s"` on the typing path | −45 KB vs the old layout; data path speed kept; typing 44–51% faster than `"z"` | `Cargo.toml` |
| own UAX #29 grapheme segmentation (`crates/input/src/grapheme.rs`) instead of unicode-segmentation: one `u32` per run of code points (`start << 5 \| class`, 1,365 runs, Hangul syllables one arithmetic run) + a `u16` index per 256-code-point block, generated by `scripts/gen-grapheme.py` from the UCD | −23.5 KB default (`.rdata` −19.5 KB, `.text` −4.8 KB), −24 KB Winsock; forward segmentation 39–56% faster than the crate (last-run cache + block index), one previous-boundary step 7–38% slower (once per keystroke); passed all of `GraphemeBreakTest.txt` 17.0.0 when generated (the file is not kept) and is tested against the crate | `crates/input` |
| lexopt + compile-time help instead of usage-rs | −145 KB (usage-argv 139 KB incl. a 40 KB KDL spec writer) | `src/cli.rs` |
| no float formatting (`{:.3}` on f64) | −15 KB | `src/cmd/ping.rs` |
| durations parsed as decimal seconds, no float parsing | (part of the lexopt change) | `src/cli.rs` |
| rt's async lane on a private thread pool (Windows) | 64-way concurrent requests 7.5× faster; no idle cost beyond 1 thread | `crates/rt/src/platform/windows/tpool.rs` |
| `/NOCOFFGRPINFO` (Windows) | −1,024 B on both builds: no POGO (COFF group) debug-directory entry, which only size tools and MSVC PGO read | `build.rs` |
| delay-load `winhttp.dll` (Windows) | idle working set −0.41 MB, private −112 KB; +2.5 KB | `build.rs` |
| delay-load `bcryptprimitives.dll` (Windows) | idle working set −144 KB, one loader thread fewer | `build.rs` |
| delay-load `ws2_32`, `secur32`, `crypt32`, `bcrypt` (Winsock build) | idle working set 4556 → 3868 KB, private 884 → 732 KB, modules 11 → 6, `--version` 5.5 → 4.7 ms; +1 KB | `build.rs` |
| segment heap (Windows manifest) | agent soak flat at 6.3–7.4 MB vs the legacy heap creeping | `harness.manifest` |
| libcurl through `dlopen` (Linux) | not a startup import | `crates/net` (dlopen2) |
| grapheme steps decided from the neighbouring bytes, not the whole string (`input`) | release, best of 5 per process, 7 processes: Ctrl+Left over a 20,000-byte word 2,253 → 92 µs, 2,000 Left steps 404 → 6.4 µs, deleting 4,000 words 4,088 → 1,968 µs (2026-11-22) | `crates/input/src/display.rs` |
| a paste in progress rescans only new bytes for its end marker (`input`) | a 1 MiB colored paste in 4 KiB reads: 682 → 8.3 ms | `crates/input/src/vt.rs` |
| exact capacities for a loaded listing (`find`) | −2.4 MB committed on a 93k-file index (paths were reserved for half the index); typing unchanged (one binary with and without the shrink, paired: ≤ 0.3%; a 2–3% difference between two builds was code layout); +512 B | `crates/find/src/lib.rs` |
| whole-character matching with an ASCII instance of the scorer (`find`) | non-ASCII queries match whole UTF-8 sequences; ASCII queries 2–3% slower than the byte-only scorer over 117k entries (paired, 15 runs; the ASCII instance reads query bytes directly and builds no character table). One instance for both (a width step per character) measured 11% (first key) to 35% (narrowed keys) slower; the second instance costs 2.9 KB | `crates/find/src/score.rs` |
| one `poll(2)` per wait for keys, the read reuses it, a short read ends the burst (Unix) | 7 → 2 polls per key (strace under a pty in a Linux microVM, 30 keys 120 ms apart: `ppoll` 225 → 67, reads 39 both; 2026-11-22) | `crates/input/src/platform/unix.rs` |

## Measured and rejected (Windows)

| Lever | Result |
|---|---|
| `+crt-static` | +97 KB; startup and idle RSS unchanged |
| mimalloc | +106 KB; idle private 0.8 → 4.4 MB; slower start |
| SSE2 mask scan in `find` (as the NEON one) | broad first keystroke over 117k entries 4% slower (paired, 11 runs, ±1%): nearly every quad has a match, so the per-lane loop is pure overhead (2026-11-22) |
| match positions only for the suggestion rows shown | 50 results' positions cost 16 µs against 7–13 ms for the keystroke's search over 117k entries (< 1%): not worth an API for lazy rows (2026-11-22) |
| `/MERGE:.rdata=.text` | −512 B, makes read-only data executable |
| `/OPT:ICF=10` | 0 (rustc already passes `/OPT:REF,ICF`) |
| rust-lld instead of link.exe | −1 KB |
| http at `"s"` | −3.5 KB; throughput inconclusive, CPU ranks above size |
| `-Cllvm-args=-enable-machine-outliner=always` | compile error on x86_64 MSVC (`.seh_endepilogue`) |
| `-Cllvm-args=-pgo-cold-func-opt=…` | rejected by rustc (clang-only option) |
| hot/cold splitting, MFS, ext-TSP flags | no size change; MFS is ELF-only |
| `-Cpanic=immediate-abort` (nightly) | −20 KB more, but a panic becomes a silent crash |
| `-Ztrim-paths`, `-Zfmt-debug=shallow` (nightly, on top of build-min) | 0 |
| `target-cpu=native` / `x86-64-v3` | not portable; no size win |
| bypassing `std::io::stdout` | ~3–5 KB; the panic path keeps std's stderr anyway |
| `/MERGE:.pdata=.rdata` (2026-11-21) | −512 B default, 0 Winsock: only padding luck at the 512 B file alignment |
| `/DEBUG:NONE` after rustc's `/DEBUG` | 0 bytes at file alignment (drops the CodeView entry); loses the PDB that `samply` and crash dumps symbolize with |
| `/emittoolversioninfo:no` (no Rich header), `/Brepro` | 0: the headers stay one 1,024 B block |
| `/volatileMetadata:no` | not a link.exe option (LNK4044); `__volatile_metadata` (1.1 KB) helps x64 emulation on Arm64 anyway |
| `/MERGE:.rsrc=.rdata` | LNK1272: link.exe refuses |
| `/FILEALIGN:4096` | +16 KB |
| `#[cold]` on cold `net` functions (`altsvc::load` / `save`, `Client::with_options`, `default_headers`) | +512 B: `cold` lowers the inline threshold at call sites but does not optimize the body for size |
| hot/cold crate split of `net` (a `net-policy` crate at `"z"`: options, policy, error, altsvc, network; a second split of Winsock connection setup) (2026-11-21) | rejected on numbers and shape. Size-optimizing every function of those front modules is worth −1.5 KB on both builds (nightly `#[optimize(size)]`, the same per-function attribute a `"z"` crate gives); the setup half of the Winsock stack adds −5 KB more. The crate would need three dependency inversions (`ClientOptions::build` → `Client`, altsvc → `platform::watch_network`, `policy::follow` → `Prepared`), put per-request checks (`knows_h3`, `for_target`, `strip_decoded`) at `"z"`, and halve cohesive modules (`tls.rs`: handshake vs `seal`/`open`; `tcp.rs`: connect vs `poll_recv`) across crates. Codex and Fable reviews agreed: option below instead |
| `#[inline(never)]` on cold `net` functions, stable (2026-11-21) | every fn of the cold set (164): −2,048 default / −5,120 Winsock; a curated entry-point set (`Client::with_options`, `AltSvcCache::new` / `persist` / `h3_failed`, `load`, `save`): +512 / +1,536. Inlining noise at 512 B granularity, not a lever. On an `async fn` it only reaches the future's constructor: the poll body stays `inlinehint` (checked in IR) |
| `HeaderName::from_bytes` (12.7 KB) off the hot path | no cheaper constructor: every `HeaderName` constructor runs `StandardHeader::from_bytes` (the match over the standard names), which equality with `header::*` constants requires; one copy in the binary. Only `http` at `"s"` shrinks it (rejected above) |

## Size anatomy (Windows x64, 2026-11-21)

Where the bytes of `harness.exe` go, cross-checked with four tools:
`scripts/size-report.sh` (sections), cargo-bloat (`.text` per function,
from the PDB), a link.exe map (`/MAP /MAPINFO:EXPORTS`, every `.rdata`
symbol) and a string scan of `.rdata`. The baseline is the integ tip before
the levers below: 524,800 bytes default, 914,944 bytes Winsock.

| Section (default build) | Bytes | What |
|---|---:|---|
| `.text` | 393,559 | code, by crate below |
| `.rdata` | 111,398 | constants, see below |
| `.pdata` | 9,804 | x64 unwind index, 12 B per non-leaf function (required by the ABI) |
| `.data` | 4,608 | statics |
| `.reloc` | 1,548 | 695 `DIR64` base relocations (ASLR) |
| `.rsrc` | 1,336 | the manifest |
| headers + padding | ~2,500 | 1,024 B headers, sections padded to 512 B |

`.rdata` (default), from the map: unicode-segmentation's grapheme tables
~24 KB (`grapheme_cat_table` alone is 18.6 KB: 1,550 `(char, char, cat)`
entries at 12 B; replaced since by our own 6.5 KB table, above), compiler jump and lookup tables ~13 KB, `.xdata` unwind
codes 13.6 KB, C++-style EH tables (`$ip2state`, `$cppxdata`,
`$stateUnwindMap`) 12.7 KB, unicode-width tables 9 KB, core's Unicode
tables 5 KB (`alphabetic`, the printable/`cn` set and `grapheme_extend` for
`{:?}` escaping, `n`, white space), printable strings 29 KB (6.8 KB of it
source paths in panic locations), imports and delay-load thunks ~6 KB,
load config, TLS and volatile metadata ~2 KB. The EH tables exist although
we build with `panic = abort`: they belong to the landing pads of the
prebuilt std (compiled with unwinding) and of std code inlined into ours.
Only rebuilding std removes them.

`.text` per crate (cargo-bloat `--crates --split-std`; generic code counts
where it is instantiated): harness 64 KB (`harness::main` 60 KB: the REPL,
editor and `ping` inlined into one function), std 49, core 47, rt 45, input
36, net 26, alloc 26, http 24 (`HeaderName::from_bytes` 12.7 KB at opt-level
3), find 12, memchr 6, bytes 5, lexopt 4.5, unicode-segmentation 3.6.
By concern: async state machines 36 KB, std path/fs/env 24 KB, `core::fmt`
20 KB, str/pattern/Unicode 19 KB, std io/stdio 14 KB, thread/sync 8 KB,
backtrace printing and demangling 8 KB, panic machinery 8 KB, the timer
B-tree 4 KB. Monomorphized families with several copies sum to 50 KB, but
nearly all are distinct bodies (`rt::task::Cell::run` per future, drop glue
per type); true duplication is small (`decode_error_kind` ×4, 2.5 KB).

Winsock `.text` (746 KB): net 250 KB (`native::exchange` 66 KB,
`H3Conn::flush` 20 KB, the connect deadline's poll 22 KB, the h3 and h2
drivers 16 + 15 KB, `Conn::on_payload` 14 KB), rt 99, core 70, harness 65,
std 55, alloc 38, input 36, http 24, find 12, miniz_oxide 9, memchr 9,
hashbrown 8.5 (removed below).

What this rules in and out:

- Linker: `/OPT:REF,ICF` folds 149 symbols and discards almost nothing
  (`/VERBOSE:REF,ICF`): fat LTO already removed the dead code. Only header
  and debug-directory bytes are left (`/NOCOFFGRPINFO` taken).
- `cargo llvm-lines` counts pre-LTO IR: its top entries
  (`Command::spawn`, `to_lowercase`, float formatting) are not in the
  binary at all. Use it for generic fan-out, not for final size.
- Cold code in opt-level-3 crates: `net` at `"z"` saves 27.5 KB (default)
  and 155 KB (Winsock), but most of that is hot code getting smaller and
  slower (the WinHTTP callback's `defer_disarm` −6 KB, `exchange`, the h2/h3
  drivers, QUIC `on_payload`, H3 `flush`). The cold share, measured with
  nightly `#[optimize(size)]` on the setup, policy, persistence and error
  functions: −1.5 KB default / −6.6 KB Winsock alone, −5.6 KB / −25.6 KB
  when those functions are also `#[inline(never)]` (they stop being inlined
  into `harness::main` and the opt-3 state machines). `#[optimize(size)]`
  is stable from Rust 1.101; at that MSRV it is the lever (see candidates),
  not a crate split (rejected above).
- `-Zprint-type-sizes`: the largest futures are a Winsock request task
  (2.6 KB), `exchange` (2.2 KB) and the h3 `State` (2.9 KB); the REPL's
  editor future is 608 B. None is large enough to cost copies.
- The default build carries nothing of the Winsock stack: no `native`,
  QUIC, HPACK, miniz_oxide or hashbrown symbols and no QUIC strings, the
  same imports, and it is 2,048 B smaller than before the QUIC work
  (92f9dcc).

Biggest remaining contributors, by tool: std's landing-pad
EH tables plus backtrace printing (~25 KB, nightly `build-std` only), cold
code compiled at opt-level 3 (above), `HeaderName::from_bytes` (12.7 KB).

Tools not used: Microsoft SizeBench is a Store-only GUI app
(`winget` id 9NDF4N1WG7D6), and rustup's llvm-tools have no
`llvm-pdbutil`; cargo-bloat reads the same PDB.

## Under load

Idle and startup are only two columns. Every lever is also judged on the
bench `net`, `rt` and `agent` groups: sequential, 64-way concurrent, 4 MB
bodies, SSE, WebSocket, TLS variants, the agent turn mix and a 1,000-turn
soak (CPU per operation, throughput, peak and steady RSS, private bytes,
threads, tail latency).

| Lever (load) | Effect | Where |
|---|---|---|
| WinHTTP: declared bodies read 64 KiB (TLS 32 KiB) at a time, not 8 KiB | 4 MB: +52–71% plaintext, +24% TLS throughput; CPU −45% / −32%; private −10% | `transfer.rs` (`9dc27e9`) |
| Winsock: 128 idle connections per origin (was 32) | 64-way concurrent 10.9k → 62k req/s, TLS 10.8k → 55k | `native/pool.rs` (`3d19068`) |
| rt async lane on a private pool | WinHTTP 64-way concurrent 10.5k → 78k req/s | `tpool.rs` (`89fcf95`) |
| WinHTTP: owed body bytes read with `WinHttpReadDataEx` (no fill), no query | seq cycles/op −8%, req/s +9%; TLS seq −4%; TLS 4 MB 394 → 645 MB/s | `transfer.rs`, `ffi::read_data` |
| WinHTTP: reads own a `Claim`, read buffer without a lock | −512 B; per-chunk cost flat | `transfer.rs` |
| Rejected: undeclared (SSE) bodies read direct with `ReadDataEx` (8 KiB) | SSE / TLS SSE inside drift (8 paired runs); would hold a buffer on every quiet stream | — |
| Rejected: no transfer deadline timers at all (probe) | seq / conc cycles unchanged: timers are not the WinHTTP overhead | — |
| Winsock: own QUIC + HTTP/3 instead of WinHTTP's (DECISIONS.md §7) | h3 seq 316k -> 134k cycles/op, 64-way 668k -> 201k, 16.5k -> 31.0k req/s, threads 72 -> 23, first request 29.6 -> 7.9 ms; +125 KB | `native/quic/` |
| Winsock QUIC: 1-RTT ACK waits (≤ 20 ms) only for a lone in-order packet that ended a stream; the next request carries it (RFC 9000 §13.2.1) | h3 seq 129k -> 106k cycles/op (-18%), p50 71 -> 62 µs, p99 389 -> 298 µs; 64-way -6% | `quic/conn.rs` (`05bd84c`) |
| Winsock QUIC: one flusher at a time, datagrams sent outside the connection lock (concurrent requests share packets) | h3 64-way 177k -> 97k cycles/op, context switches/op 4.1 -> 1.8; 2% loss 64-way 142k -> 92k | `quic/h3.rs` (`60a9df5`) |
| Winsock QUIC: UDP receive offload (`UDP_RECV_MAX_COALESCED_SIZE`, `WSARecvMsg`) | 10 MB download -14% cycles/op, 536 -> 642 MB/s; rest within drift | `quic/udp.rs` (`4c429d0`) |
| Winsock QUIC: reassembly on a sorted `Vec` (≤ 128 holes), peer uni streams in a `Vec`, SETTINGS without a sort | -15.9 KB (`BTreeMap<u64, Vec<u8>>` and `quicksort<u64>` code gone) | `quic/conn.rs`, `quic/h3.rs` (`602be9a`, `6d3f821`) |
| Winsock: one struct-of-arrays `VecMap` (keys scanned in a `Vec`, values beside them) instead of five `HashMap`s (QUIC streams, HTTP/3 requests and stream ids, HTTP/3 pool, proxy routes); fresh ids push without a scan, MAX_DATA wakes streams in one pass, proxy eviction takes the soonest-expiring route, the pool drops closed connections | −15.5 KB (hashbrown, SipHash, `RandomState` gone). h3 paired, 8 runs: seq 106.8k → 104.4k cycles/op, 64-way 71.3k → 68.5k, handshake, SSE, loss and rebind all `~`; `big` cswitch/op flagged +12% at 8 runs, `~` (+5%, ±11%) at 16, cycles flat; RSS / private flat | `platform/windows/vecmap.rs` |
| Winsock QUIC: stream send queue holds the writer's `Bytes` (a request body is never copied before packets) | h3 10 MiB upload peak commit 35.2 → 13.2 MB, private −13% | `quic/conn.rs` `TxQueue` |
| Winsock QUIC: UDP send offload (`UDP_SEND_MSG_SIZE` via `WSASendMsg`, runs of equal-size datagrams up to 65,000 B; per datagram where the stack refuses) | h3 up10m 122M → 39.6M cycles/op (0.33), up1m 13.8M → 4.9M (0.36), 171 → 217 MB/s at 1 MiB; rest within drift | `quic/udp.rs`, `quic/h3.rs` |
| Winsock: a cold origin's first h2-offering dial decides (requests behind it wait for its ALPN; HTTP/1.1 marks the origin) | cold 64-way h2: 14-31 → 1 TCP connection, private −7%, cycles within drift | `native/pool.rs` |
| Winsock TCP: a connect is done when writable; `SO_ERROR` only when an error notification also marked it readable | `getsockopt(SO_ERROR)` blocked 11-25 ms in 1-8% of fresh connects: handshake p99 h1 25.9 → 5.7 ms, h2 27.2 → 6.6 ms | `native/tcp.rs` |
| Winsock QUIC: `HyStart++` (RFC 9406) | loopback and loss scenarios within drift; over a 20 ms / 100 MB/s relay not resolved (the relay's ACK batching dominates); kept for real paths | `quic/hystart.rs` |
| Winsock QUIC: `ACK_FREQUENCY` (draft-ietf-quic-ack-frequency) to servers that advertise `min_ack_delay`: an ACK every quarter window, steps of 2^n up to 256 packets | h3 up10m 172-232 → 69 context switches per POST, up1m 26-38 → 11; cycles 0.80 (not resolved) | `quic/conn.rs` `AckFrequency` |
| Winsock QUIC: packet threshold adapts to proven reordering (≤ 32), a recovery episode whose losses all arrive late is undone | `www.litespeedtech.com` 1 MiB h3 POST: timed out (23 of 28 "losses" were reordering, window 3-15 KB) → ~2 s; loopback within drift | `quic/conn.rs` `spurious` |
| Winsock h2 / h3: body consumer woken once per receive batch (`ChunkSender::push_quiet` + `wake`), h3 DATA sliced in place (no copy through the frame buffer) | big / burst / sse within drift (sse h3 0.89 ±10%, h2 0.91 ±7% at scale 10) | `reactor.rs`, `h2.rs`, `quic/h3.rs` |
| Rejected: `ACK_FREQUENCY` capped at 32 packets | up10m still 162-172 context switches per POST | — |
| Rejected: cap a USO send at 16 segments | loss events per 10 x 10 MiB unchanged (34-82 vs 33-56): the loss was the bench server's 64 KiB receive buffer | — |
| Rejected: QUIC receive outside the connection lock too (arena of datagrams, then one locked pass) | 64-way a little better than sending-only (83k vs 97k), but 10 MB +30% and handshake +12% context switches/op | — |
| Rejected: QUIC pacing; 0-RTT | requests and ACKs stay in the initial window; SChannel's QUIC mode has no early secrets | — |
| Rejected: WinHTTP HTTP/3 session options (`MAX_CONNS_PER_SERVER` 1 / 4, `DISABLE_STREAM_QUEUE`, `FIRST_AVAILABLE_CONNECTION`) | always 64 QUIC connections for 64 concurrent requests; cycles inside drift | — |
| Rejected: run the task a WinHTTP callback wakes inline in the callback (`rt` worker turn on the WinHTTP thread) | seq h1 / h2 / h3 +0.8% / -1.7% / +3% cycles, context switches/op unchanged (2 / 5 / 4): the sequential consumer is a `block_on` thread, which no callback can run; 64-way mixed (h2 -8%, h3 +15%); and a task blocking there would stall WinHTTP's I/O thread | — |

WinHTTP's private memory at 64-way concurrency (63–79 MB) is a transient,
not retention: sampled every 250 ms after a burst it holds ~70 MB for about
0.5 s, then the segment heap decommits and it settles at ~9 MB (TLS ~17 MB),
level with reqwest (9.4 / 12.7 MB). The bench reports both: `private_kb` at
the burst's end, `settled_private_kb` after 2 s quiet (Winsock 2.2 / 3.4 MB).
The peak itself is inside async WinHTTP (sync WinHTTP on 64 threads: 11 MB).

Open, measured: TLS handshake rate (WinHTTP and the Winsock stack both
~390–420/s on SChannel vs reqwest 970/s, at lower process CPU than reqwest:
the wait is outside the process); `net` on WinHTTP uses ~16% more cycles per
sequential request than synchronous WinHTTP (205k vs 177k; 218k before the
`ReadDataEx` change). The extra hop is the wake of the thread awaiting the
response (a `block_on` thread in the bench, the agent's main loop in the
app): running the woken task inside the callback cannot remove it (measured,
rejected above). See DECISIONS.md §3.

### The rt lanes (Windows, 2026-11-21)

Lane-lock contention, counted in a probe build (try-lock first, then time
the wait; not committed). `fanout`, one process, 7.1M tasks: producer pushes
7.1M (11% contended, 235 ms waiting), consumer relocks after a batch 1.07M
(62% contended, 260 ms), 3.6 consumers draining on average over 6.6-task
batches, and 165k consumer starts (`SubmitThreadpoolWork`), one per 43
tasks: consumers outran the one producer, found the queue empty, retired,
and the next push started another. The over-provisioned consumers fighting
over crumbs were the cost, not the producer's lock.

Late wakes: `examples/wake_latency.rs` times one event at a time. Idle
machine, readiness → task poll through the lane and a `block_on` thread are
within each other's spread (both p50 ~130 µs at a 3 ms gap from deep idle,
p99 ~300 µs, a > 5 ms outlier in 0–0.3% of 3,000-event runs, varying from
run to run with the rest of the machine). With another process spinning 16
threads, the Thread Pool is the late hop: a bare work object's submit →
callback p50 3.0–3.9 ms, > 5 ms in 35–43% of wakes; socket readiness → task
poll p90 15 ms (38% > 5 ms), against p50 7 µs / worst 38 µs for a thread
parked on a condition variable and a worst 2.3 ms for the `block_on` path.
A pool worker is released without the wait-satisfaction priority boost a
parked thread gets, so it waits out a quantum behind equal-priority work;
a callback that raises its own thread to `ABOVE_NORMAL` is clean, and
`TP_CALLBACK_PRIORITY_HIGH` cuts the p50 to 25 µs but keeps a 0.6–0.8%
> 5 ms tail even unloaded. `SetThreadpoolThreadMinimum(1)` changed nothing
(two pool threads served every event already: no thread creation involved).

`timers` noise is bimodal per process, in the baseline too: p50 lateness
sits at ~0.58 ms or ~1.4 ms (p99 ~1.3 or ~4–5 ms) depending on the process,
so a 12-run pair moves ×0.6–×2.7 on it with nothing changed; cycles/op
follow (±6–14% A/A). The expiries run on Thread Pool timer / wait
callbacks, so the dispatch delay above applies to them too; not resolved
in this round. `blocking` (±8–10%) is the same pool's callback dispatch.

| Lever (rt lanes) | Effect | Where |
|---|---|---|
| The last consumer's cheap/heavy verdict lives in the queue (a fresh consumer batches at once), and a backlog of cheap new tasks the draining consumers take in their next batch asks for no extra consumer while one took a batch in the last 64 µs (a woken task always asks) | three paired 12-run sets: fanout 0.77 / 0.82 / 0.81 cycles/op (A/A 0.84, ±23%), context switches/op 0.50 / 0.49 / 0.53 (`better` in all three); spawn, pingpong, blocking, cpu, net seq / conc / TLS on both stacks flat; harness.exe size unchanged (508,416 / 880,128 B) | `queue.rs` `wants_consumer` |
| Narrowed: the same rule for woken tasks too (the first version) | one 12-run set: timers p50 lateness ×2.7 (runs 0.14–6.1: inside the per-process bimodality below, not resolved), so woken tasks, which someone waits on, now always ask; the net and cpu rows above were measured on this first version | — |
| The IOCP's drainers are the port's own waiters and run the task a readiness notification woke themselves (the first of its last batch; the rest go to the lane), while another drainer waits on the port; up to the CPU count, spares exit after idling; completion keys are generation-slab tokens | loaded (16 spinning threads), readiness → poll over 5 ms: 0.1–0.4% (base 23–35%), p50 27–160 µs (base 0.2–3.4 ms); idle machine over 1 ms 48–56 per 3,000 (base 144–182). Winsock seq cycles/op −10%, context switches −25%, req/s +17%, p50 −15%; TLS seq −9% / +16% / −16%; 64-way req/s +13%, context switches −34% but 26 → 40 threads; WinHTTP rows, rt group, big, SSE flat; idle threads and CPU equal; +1 thread while sockets are active (the spare); harness.exe default 508,416 B unchanged (the drainer code is only reachable from socket registrations), Winsock 883,712 → 887,808 B | `windows/reactor.rs`, `windows/slab.rs` |
| Rejected: the same with at most two drainers (one runs, one waits) | 64-way threads 26 → 27, but 64-way cycles/op +13% and req/s −4% (runs disagree); seq and TLS seq gains the same | — |
| Rejected: a separate readiness lane of own `Condvar`-parked threads (only readiness wakes there) | loaded tail gone (over 5 ms 0–0.07%), but one more hop per wake: Winsock seq +9.4% cycles/op, TLS seq +8.1%, 64-way +15%; default build +20 KB | — |
| Rejected: async lane on our own parked threads (the Linux lane: `Condvar` park, unpark per wake) | late-wake tail gone under load (readiness → poll worst 0.57 ms vs p90 15 ms), parity idle; but fanout ×2.95 cycles/op and ×3.3 peak RSS, timers ×1.86, Winsock seq ×1.17 and TLS seq ×1.23 cycles/op, 64-way ×1.45 (10 paired runs) | — |
| Rejected: displaced spawns and in-turn wakes deferred into the thread's wake batch (one lock per 64 pushes) | producer locks 7.1M → 189k, but fanout unchanged (consumer relock contention rose to 750–980 ms waiting), spawn +13%, pingpong +11% (a batch scope per task) | — |
| Rejected: `SetThreadpoolThreadMinimum(1)` on the async pool | late-wake tail unchanged | — |

### The Winsock stack

Levers rejected for the WinHTTP build were judged on a build whose CPU is
mostly inside WinHTTP. The Winsock stack does its own parsing, TLS framing
and HTTP/2, so each lever is measured again there (`--features winsock`;
`FEATURES=winsock bash scripts/pgo.sh`). Measured 2026-11-20, AC power,
before the Winsock build had its own QUIC (a241b52, +125 KB; 909,312 bytes
plain on the 2026-11-21 tip):

| Lever on Winsock | Size | Effect |
|---|---:|---|
| plain (net at opt-level 3) | 790 KB | baseline |
| net at `"s"` / `"z"` | −78 / −109 KB (bench build) | SSE −23% / −34%, TLS SSE −81% / −73%, TLS 4 MB −14% / −20%: rejected, net stays at 3 |
| PGO | 838 KB | training phases: seq −5%, conc −2%, 4 MB −8%, find −12%, rest flat |
| build-min (nightly) | 673 KB | 4 MB −7%, rest flat: pure win where nightly is allowed |
| build-min + PGO | 733 KB | seq −7%, 4 MB −18%, find −20%, rest flat |

rust-lld on Winsock (2026-11-21): 787,968 → 785,920 bytes (−2 KB: .rdata −2.2 KB, .text −211 B), same imports, delay-loads and manifest. Not adopted: still a toolchain switch for 0.26% (−1 KB on WinHTTP).

## Candidates, not yet measured

Bin-only linker arguments go in the root `build.rs` as
`cargo:rustc-link-arg-bins=…` (target-gated), so build scripts and proc macros
are never linked with them. Measure each with `scripts/size-report.sh` on that
OS before and after.

### Linux (glibc)

| Lever | Flags | Expected | Risk / prerequisite |
|---|---|---|---|
| Packed relative relocations (RELR) | `-Wl,-z,pack-relative-relocs` | reported 9–19% smaller files elsewhere (vtables, `&str` statics, panic locations are RELATIVE relocations); fewer pages touched at load | needs glibc ≥ 2.36 at run time (Ubuntu 22.04 has 2.35: the binary would not start) and lld ≥ 15 or binutils ≥ 2.38. Candidate for a "modern Linux" lane, not the default |
| Identical code folding | `-Wl,--icf=safe` (or `all`) | a few % of `.text` | lld only: x86_64-linux-gnu links with rust-lld by default (Rust ≥ 1.90), aarch64 still uses the system `cc`/ld.bfd, where the flag is an error. `all` breaks function-pointer equality |
| PGO | `mise run build-pgo` | as on Windows: faster hot paths, slightly bigger | train on Linux; profiles are per target |
| Call-graph ordering from PGO | lld uses the profile's call-graph section; newer lld: `--bp-startup-sort=function` | fewer startup page faults | lld version; unmeasured |
| BOLT | `-Wl,-q` then `llvm-bolt` (cargo-pgo) | rustc gets a few % on top of PGO | x86_64 ELF only; strip after BOLT; low payoff for a ~0.5 MB binary |
| Startup imports | check `needed:` in `size-report.sh` | should be libc, libm, libgcc_s only (libcurl is `dlopen`ed) | — |
| Rejected up front | static musl (no `dlopen` for libcurl), non-PIE / `relocation-model=static` (no ASLR), `-z norelro` (security) | | |

### Android

| Lever | Flags | Expected | Risk / prerequisite |
|---|---|---|---|
| Packed relocations | `-Wl,-z,pack-relative-relocs` (API ≥ 30) or `-Wl,--pack-dyn-relocs=android` (any API, lld) | as Linux | minSdk decides which |
| 16 KB page alignment | `-Wl,-z,max-page-size=16384` | required for 16 KB-page devices (Android 15+); NDK r28+ does it by default | older NDKs: check `llvm-readobj --program-headers` alignment |
| ICF | `-Wl,--icf=safe` | as Linux | NDK links with lld, so available |
| PGO | per target, trained on a device | | needs a device run of the training workload |

### macOS / iOS

| Lever | Flags | Expected | Risk / prerequisite |
|---|---|---|---|
| Chained fixups | deployment target ≥ macOS 12 / iOS 15 (`MACOSX_DEPLOYMENT_TARGET=12.0`); rustc's aarch64-apple-darwin default is 11.0 | smaller `__LINKEDIT`, faster dyld binding | drops macOS 11; numbers unverified |
| Drop unused dylibs | `-Wl,-dead_strip_dylibs` | fewer dylibs mapped at start | a dylib loaded only for its initializers would vanish; check `dylibs:` in `size-report.sh` |
| ICF | `-Wl,-icf` (ld-prime, unverified) or lld's `--icf=safe` | a few % of `__text` | linker-specific |
| Machine outliner | already on for minsize (`"z"`) functions on AArch64 | — | nothing to do; verify with a size diff of `"z"` vs `"s"` crates |
| PGO + order file | `mise run build-pgo`; `-Wl,-order_file` from the profile | startup page faults | unmeasured |
| Already default | `-dead_strip`; `-Wl,-x` is redundant with strip | | |

### Windows, remaining

| Lever | Expected | Notes |
|---|---|---|
| `#[optimize(size)]` + `#[inline(never)]` on `net`'s cold functions (all OSes), once the MSRV is Rust 1.101 (stabilized there; nightly 1.102 already accepts it without a feature gate) | −5.6 KB default / −25.6 KB Winsock, measured on nightly 1.102 against nightly (2026-11-21): the front (Client construction, altsvc load / save / persist, options, policy, error formatting) and Winsock connection setup (route, tcp resolve / connect, SChannel handshake and verify, Negotiate, QUIC TLS and key derivation). The poll body of an `async fn` inherits `optimize(size)` (checked in IR) but not `inline(never)`, so cold async setup stays outlined through `native::outline`. Splitting `native/tls.rs` and `tcp.rs` into handshake / record and connect / socket files first would let "cold" be a whole file. Re-measure on 1.101, and with `build-pgo` |
| Fewer CRT API-set imports | a few loader lookups | `api-ms-win-crt-*` come from std/vcruntime; only `+crt-static` removes them (rejected above) |
| PGO with rust-lld | lld-link honours call-graph ordering; link.exe does not | try `-Clinker=rust-lld` together with `build-pgo` |
| `/DELAYLOAD` for other DLLs | only DLLs not needed at start qualify; today's startup set is the minimum | re-check `imports:` whenever a dependency is added |

## Tools

- `scripts/size-report.sh [binary] [baseline]`: sections, startup imports
  vs delay-loads (PE), needed libs and relocation counts (ELF), dylibs
  (Mach-O), and the per-section delta. Needs `rustup component add llvm-tools`.
- `cargo bloat --release --crates` / `-n 40` and `cargo llvm-lines --release`
  (`cargo install cargo-bloat cargo-llvm-lines`, or a local, gitignored
  `mise.local.toml`): what takes space, and which generics
  multiply. Generic code is attributed to the crate that instantiates it.
- `scripts/pgo.sh` (`mise run build-pgo`): its training run prints phase
  timings, so plain-vs-PGO comparisons need no extra harness.
- Per-crate opt-levels for an experiment: `cargo build --release --config
  'profile.release.package.<crate>.opt-level="s"'` (environment variables do
  not reach package overrides).
