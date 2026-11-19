# Open decisions

Revisit these decisions around November 2027. The measurements are from
November 2026 on Windows 11 Insider build 26340 with rustc 1.100 / LLVM 23.
For the long-lived agent workload, prioritize RAM, idle CPU, cold and warm
start, leaks and binary size before throughput. Evaluate changes as defaults.

## 1. Release optimization level

**State:** workspace release profile is opt-level 3 for the library crates
(fat LTO, codegen-units 1, panic = abort, strip); `harness` is `"s"`,
`usage-rs` `"z"`.

**Candidate:** net, rt, qos, http, bytes, memchr and the program crate at `"s"`.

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

## 4. PGO: rejected, recheck if the toolchain changes

Stable PGO added 21–26 KB at O3 and 32–79 KB with net at `"s"`.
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
