# Open decisions

Revisit these decisions around November 2027. The measurements are from
November 2026 on Windows 11 Insider build 26340 with rustc 1.100 / LLVM 23.
For the long-lived agent workload, prioritize RAM, idle CPU, cold and warm
start, leaks and binary size before throughput. Evaluate changes as defaults.

## 1. Release optimization level

**State (2026-11-20):** `"z"` by default (fat LTO, codegen-units 1,
panic = abort, strip); opt-level 3 for the data path (rt, net, http, bytes,
memchr, atomic-waker); `"s"` for the typing path (harness, input, find,
unicode-segmentation, unicode-width). Generic code compiles in the crate that
instantiates it, so `harness` carries the editor's `Editor<Mentions>` and stays
`"s"`: `"z"` there measured 44% slower repaint, and `"z"` on find 51% slower
typing search. harness.exe 776 KB (all 3) → 726 KB (previous layout) → 681 KB
(this layout), then 522 KB after replacing usage-rs (139 KB) with lexopt.
Details and the rejected levers: [OPTIMIZATION.md](OPTIMIZATION.md).

**Candidate (still open):** net, rt, qos, http, bytes, memchr at `"s"` as well.

| Fixed `net-ref` build | opt-level 3 baseline | `"s"` set |
|---|---:|---:|
| net-ref, WinHTTP (default) | 420 KB | 354 KB |
| net-ref, `winsock-transport` | 690 KB | 553 KB |

In the [paired follow-up](../bench/SIZE_RESULTS.md#follow-up-measurements-with-compiler-flags-pgo-and-nightly-build-std),
WinHTTP SSE throughput fell 13–16%. Winsock SSE took 11–20% more cycles
per event and soak turns used 15–20% more CPU. The Winsock cold-start
outlier affected all builds in that round, including the baseline.
The initial `"z"` experiment measured 24–34% more cycles per SSE event
and 11–14% more CPU per streamed turn, ruling it out.

**Settles it:** whether SSE decode CPU (≈30 extra cycles per event, next to
network time per event) ever shows up in a real agent profile. If not, adopt.

## 2. Nightly for release builds (`build-std`)

Only Winsock needs it to meet the 500 KB net-client budget; the default
WinHTTP build is under budget on stable.

**Opt-in lane today:** `mise run build-min` = `-Zbuild-std=std,panic_abort
-Zbuild-std-features=optimize_for_size -Zlocation-detail=none`: harness.exe
522 KB → 431 KB, panic messages kept (file/line `<redacted>`), idle RSS, startup
and find typing unchanged or faster. `-Ztrim-paths` adds nothing on top;
`-Cpanic=immediate-abort` would save 20 KB more and stays rejected (below).
Releases still ship from stable.

**Candidate set:** `-Zbuild-std=std,panic_abort -Zbuild-std-features=panic-unwind`
(no backtrace), `-Zlocation-detail=none`, `-Ztrim-paths`, plus the `"s"` set.
WinHTTP 281 KB, Winsock 464 KB. No CPU cost of its own beyond `"s"`.

Diagnostics: panic messages kept; file/line shown as `<redacted>`; no
backtrace (already unsymbolized, because releases are stripped).

Rejected even on nightly:

- **`-Cpanic=immediate-abort`:** saves a further 48–56 KB, but a panic
  becomes a silent illegal-instruction crash with no hook.
- **`-Zfmt-debug=none|shallow`:** saves 4–8 KB but changes `{:?}` output,
  which a WebSocket protocol-error message and callers logging `NetError` use.
- **Virtual-function elimination:** not buildable through cargo.

**Cost:** a dated nightly pinned for the release job only, with stable kept for
development and CI and the gates run once per pin. `cargo check -Zbuild-std`
passes for the Android, macOS, iOS, Linux and Windows-arm64 targets, but
linking those targets with build-std is untested. These flags have changed
before (`panic_immediate_abort` became `-Cpanic=immediate-abort`), so every pin
bump needs a size and panic-output check.

**Settles it:** stabilization of `build-std`, `location-detail` and
`trim-paths`, or Winsock becoming the default stack (§3) while still over
budget on stable.

## 3. Default Windows stack: WinHTTP or `winsock-transport`

**State:** WinHTTP is the default; our own Winsock stack (h1, h2, WS, proxies,
SChannel TLS, SSPI Negotiate/NTLM) sits behind the non-default
`winsock-transport` feature. WinHTTP still carries HTTP/3 either way.

| Agent workload (`bench/AGENT_RESULTS.md`) | WinHTTP | Winsock |
|---|---:|---:|
| net-ref size, `"s"` set | 354 KB | 553 KB |
| cold start (first turn) | ~53 ms | ~22 ms |
| idle private memory | 3.3 MB | 1.8 MB |
| idle handles | 366 | 163 |
| 30k-turn soak, private / handles / threads | 6.3 MB / 370 / 7 | 4.9 MB / 231 / 11 |

Under load (bench `net` group, 2026-11-20, after the Winsock idle-pool fix
`3d19068` and WinHTTP bulk reads `9dc27e9`; same machine and run):

| Scenario | WinHTTP | Winsock |
|---|---:|---:|
| 64-way concurrent, req/s / CPU per req / private | 42k / 211 µs / 63 MB | 62k / 78 µs / 13 MB |
| 64-way concurrent TLS, req/s / private | 38k / 79 MB | 55k / 16 MB |
| sequential, CPU per req | 89 µs | 22 µs |
| 4 MB download, MB/s (before bulk reads) | 934 | 2,017 |
| agent turn, Mcycles / idle wakeups/s / soak B/turn | 129 / 0.89 / 672 | 81 / 0.30 / 308 |
| agent cold first turn | 71 ms | 142 ms* |

\* Winsock waits up to 100 ms for `100 Continue` before a first large upload
to an origin that may ask for Windows credentials, and `localhost` counts as
intranet: the bench's agent server is local. Internet origins never wait;
a local model server (Ollama, LM Studio) would, once per origin.

The WinHTTP memory under concurrency is the OS heap, not our code: a minimal
async WinHTTP client shows the same commit growth with the segment heap. It
is also transient (2026-11-21): ~0.5–0.75 s after the burst the heap
decommits and private bytes settle at 9.6 MB (TLS 17.4 MB) vs Winsock's
2.2 / 3.4 MB (`settled_private_kb`), so for an agent that idles between
bursts the gap is ~7–14 MB, not ~60.

**Gates passed:** the soak (flat, no leak), replay safety (one resend rule,
Chromium's `ShouldResendRequest`), randomized parser input, client churn,
the live tests including real h2. See the [agent benchmark](../bench/AGENT_RESULTS.md#heap-retention)
for the heap measurements.

**Gates still open, not possible on the machine used:**

- Kerberos against a real domain.
- Per-URL PAC routing against a real PAC/WPAD setup.
- The agent workload rerun against trusted certificates with real h2 servers.

**Settles it:** those three gates, plus §2 (Winsock is only under 500 KB on
nightly).

## 4. PGO: opt-in lane, not the default

**State (2026-11-20):** `mise run build-pgo` (and `build-min-pgo` on nightly)
runs `scripts/pgo.sh`: an instrumented build with the exact release profile,
the `examples/pgo-train` workload (net + rt over loopback HTTP, find typing,
the real binary), `llvm-profdata merge`, the optimized build, and a count of
profile hash mismatches (0 so far). With today's layout: find typing −18%,
rt scheduling −6%, net and process start flat; harness.exe 521 → 555 KB
(nightly 406 → 427 KB). Stable rustc cannot optimize cold code for size:
`-pgo-cold-func-opt` is a clang option and rustc rejects it, so PGO trades
size for speed here and stays opt-in.

Earlier measurements: stable PGO added 21–26 KB at O3 and 32–79 KB with net at `"s"`.
Nightly PGO reduced the O3 build-std sizes, but its binaries were larger than
the corresponding size-optimized builds. Winsock request and WebSocket
round trips used about 7% fewer cycles with PGO. Each release and target
needs its own training run. See [sizes and paired runs](../bench/SIZE_RESULTS.md#follow-up-measurements-with-compiler-flags-pgo-and-nightly-build-std).

Recheck if LLVM's profile-guided size optimization for cold code starts
shrinking Rust binaries.

Also measured with no win, each under 1.5 KB or a growth:

- rust-lld, with or without tail merging
- `-Ctarget-cpu=x86-64-v2` and `x86-64-v3`
- share-generics
- `-Zmir-opt-level`
- `-Zinline-mir`
- cross-crate inlining
- std `windows_raw_dylib`

link.exe already gets `/OPT:REF,ICF`.

## 5. WinHTTP drops a request on a closing keep-alive connection

Seen on build 26340: a request sent onto a kept-alive connection as the server
closes it sometimes gets no callback at all after `WinHttpSendRequest` returns
pending. That held with every callback enabled, with WinHTTP's own timeouts,
and with each session option we set turned off. Only disabling keep-alive
avoided it.

Evidence:

- the 30k soak froze at turn ~25k;
- the stale keep-alive test failed in 10 of 440 parallel runs;
- a probe with our resend rule off lost 1 in 9,600.

Mitigation in place (`b649900`): the connect deadline holds until the request
head is written, so a lost request fails as `Timeout { Connect }`, after 60 s
with defaults, instead of hanging. It is not resent, because the server may
have it.

The standalone repro (`bench/whrepro`, plain `windows-sys`, none of our code)
showed it at roughly 1 in 1,500–4,000 sends that land on the close. On a later
rerun it showed 0 in 48,000, so the rate depends on timing and machine load.
`net`'s ignored `stale_keepalive_race_is_bounded` stress test is the other
reproducer.

**Recheck on a newer Windows build:**

```sh
cd bench/whrepro && cargo run --release -- 8 1500   # threads, turns per thread
cargo test -p net --lib -- --ignored stale_keepalive_race_is_bounded
```

If it no longer reproduces, the mitigation can stay: it is only the connect
deadline applied consistently, and it makes connect timeouts precise.

**Possible follow-up:** `WINHTTP_OPTION_FAILED_CONNECTION_RETRIES` (stale-connection
condition) cut ordinary stale-connection errors in the repro from about 4,500
to 1 per 12,000, POSTs included, but did not prevent the lost callbacks. It
might replace part of our resend path on WinHTTP.

## 6. Smaller deferred items

- **Winsock inflate queue:** everything decoded from one compressed read enters
  the body queue even while the consumer is paused, up to about 1,000× the read
  size in the worst case. Fixing it means pausing decode mid-read in both the
  h1 and h2 paths.
- **h2 malformed response header:** a forbidden header fails the whole
  connection (COMPRESSION_ERROR) rather than only that stream. Safe, but
  heavier than needed.
- **Chromium //net ideas not yet done:**
  - PAC per-URL granularity and proxy-config invalidation;
  - SSE and read-buffer retention;
  - bounding connection counts;
  - h2 connection credit recovery.
- **Process durability and sessions** (hibernate, snapshot, CRIU-style
  restore): researched, deliberately not built.

## Re-measuring

- **Any binary, any OS:** `bash scripts/size-report.sh [binary] [baseline]`
  (sections, imports / delay-loads, ELF relocations, Mach-O dylibs).
- **Per-OS levers and their status:** [OPTIMIZATION.md](OPTIMIZATION.md).

- **Sizes:** `bench/netref` is a fixed program, `net-ref`, with `net-ref-base`
  as the same program without net. Build it with
  `cd bench/netref && cargo build --release [--features winsock]`, adding
  `--config 'profile.release.package.<crate>.opt-level="s"'` per crate. For
  nightly, add `cargo +nightly build --release --target x86_64-pc-windows-msvc
  -Zbuild-std=std,panic_abort -Zbuild-std-features=panic-unwind -Ztrim-paths`
  with `RUSTFLAGS="--cfg netref_shipping -Zlocation-detail=none"`.
- **Perf:** paired, interleaved runs of the `bench/netvar` variants (see
  `bench/SIZE_RESULTS.md`), with `BENCH_PREBUILT=1` to run prebuilt binaries.
- **Agent workload and soak:** see `bench/AGENT_RESULTS.md` and `bench/soak`.
