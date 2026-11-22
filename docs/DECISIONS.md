# Open decisions

Revisit these decisions around November 2027. The measurements are from
November 2026 on Windows 11 Insider build 26340 with rustc 1.100 / LLVM 23.
For the long-lived agent workload, prioritize RAM, idle CPU, cold and warm
start, leaks and binary size before throughput. Evaluate changes as defaults.

## 1. Release optimization level

**State (2026-11-20):** `"z"` by default (fat LTO, codegen-units 1,
panic = abort, strip); opt-level 3 for the data path (rt, net, http, bytes,
memchr, atomic-waker); `"s"` for the typing path (harness, input, find,
unicode-width). Generic code compiles in the crate that
instantiates it, so `harness` carries the editor's `Editor<Mentions>` and stays
`"s"`: `"z"` there measured 44% slower repaint, and `"z"` on find 51% slower
typing search. harness.exe 776 KB (all 3) → 726 KB (previous layout) → 682 KB
(this layout), then 522 KB after replacing usage-rs with lexopt (−145 KB) and
dropping float formatting (−15 KB); 508,416 bytes at c1abbd4 (2026-11-22).
Details and the rejected levers: [OPTIMIZATION.md](OPTIMIZATION.md).

**Candidate (still open):** net, rt, qos, http, bytes, memchr at `"s"` as well.

| Fixed `net-ref` build (2026-11-19, before Winsock's own QUIC) | opt-level 3 baseline | `"s"` set |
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
WinHTTP build is under budget on stable. (The Winsock sizes in this section
predate its own QUIC, a241b52, which added ~125 KB at opt-level 3; on today's
code nightly alone likely no longer brings Winsock under 500 KB: remeasure
before deciding.)

**Opt-in lane today:** `mise run build-min` = `-Zbuild-std=std,panic_abort
-Zbuild-std-features=optimize_for_size -Zlocation-detail=none`: harness.exe
522 KB → 431 KB (2026-11-20), panic messages kept (file/line `<redacted>`), idle RSS, startup
and find typing unchanged or faster. `-Ztrim-paths` adds nothing on top;
`-Cpanic=immediate-abort` would save 20 KB more and stays rejected (below).
Releases still ship from stable.

**Candidate set:** `-Zbuild-std=std,panic_abort -Zbuild-std-features=panic-unwind`
(no backtrace), `-Zlocation-detail=none`, `-Ztrim-paths`, plus the `"s"` set.
WinHTTP 281 KB, Winsock 464 KB (net-ref, before own QUIC). No CPU cost of its
own beyond `"s"`.

Diagnostics: panic messages kept; file/line shown as `<redacted>`; no
backtrace (already unsymbolized, because releases are stripped).

Rejected even on nightly:

- **`-Cpanic=immediate-abort`:** saves a further 48–56 KB on the net-ref
  candidate set (20 KB on harness.exe build-min), but a panic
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
`winsock-transport` feature. HTTP/3 is WinHTTP's in the default build and
our own QUIC in the Winsock build (§7).

| Agent workload (`bench/AGENT_RESULTS.md`) | WinHTTP | Winsock |
|---|---:|---:|
| net-ref size, `"s"` set (before own QUIC) | 354 KB | 553 KB |
| cold start, ms from `main` to the first event | ~53 ms | ~22 ms |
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
rt scheduling −6%, net and process start flat; harness.exe 522 → 555 KB
(nightly build-min 431 → 460 KB). Stable rustc cannot optimize cold code for size:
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

Done since (2026-11-22), no longer deferred: the Winsock decoder stops at
the consumer's high water and holds the rest of a compressed read until it
resumes (h1, h2 and h3; it could queue ~1,000x the read), and a malformed
h2 response header resets only its stream (`PROTOCOL_ERROR`; a real HPACK
error is still the connection's `COMPRESSION_ERROR`).

- **Chromium //net ideas not yet done:**
  - PAC per-URL granularity and proxy-config invalidation;
  - SSE and read-buffer retention;
  - bounding connection counts;
  - h2 connection credit recovery.
- **Process durability and sessions** (hibernate, snapshot, CRIU-style
  restore): researched, deliberately not built.

## 7. HTTP/3 on Windows: WinHTTP, MsQuic, or our own QUIC

**State (2026-11-21):** the Winsock build speaks HTTP/3 itself
(`native/quic/`): a client QUIC v1 connection as a sans-I/O state machine,
one connected Winsock UDP socket per connection on `rt`'s reactor, TLS 1.3
from SChannel's QUIC mode, BCrypt AES-GCM / AES-ECB packet protection,
HTTP/3 shaped like our HTTP/2 layer (one driver task per connection,
requests send inline under the lock), QPACK with table capacity 0. WinHTTP
is only the proxy resolver there. The default build keeps WinHTTP's HTTP/3.

**Why not WinHTTP's HTTP/3:** its per-request cost. It does multiplex, but
only onto a connection that exists: 64 concurrent requests to a cold
origin open 45-64 QUIC connections (MsQuic and quinn: 1), with raw
synchronous WinHTTP as with `net`, and whatever `MAX_CONNS_PER_SERVER`
(1, 4), `DISABLE_STREAM_QUEUE` or `FIRST_AVAILABLE_CONNECTION` say; after
one warm request, the same 64 share 1. Since 2026-11-21 the default build
holds HTTP/3 requests to a cold origin until the first one's head is
written (`platform/windows/dial.rs`), so a cold 64-way start opens 1
connection: +14-29% req/s, same cycles/op (`bench/H3_RESULTS.md`, "WinHTTP
HTTP/3 dial coalescing"). The CPU gap stays: 540k cycles/op at 64-way on
one connection vs 90k for ours, plus 150k/op in the System process
(msquic.sys; ours 10k); 2.8x sequential, 3.4x handshake p50 (8.3 vs 2.4 ms;
~8.8M handshake cycles with the System process's 7.4M, vs 2.6M). HTTP/2 is not
gated: one TCP connection serves 64-way slower than WinHTTP's own fan-out,
because WinHTTP serializes request heads per h2 connection (`REQUEST_TIMES`:
p50 664 µs before header compression starts at 64-way, 2 µs sequential).

**Fair comparison (2026-11-21):** in the bench's `accept_invalid_certs` mode,
WinHTTP used to build the certificate chain that the Winsock stack's
`Verify::Skip` never builds. The first build in a process loads the chain
engine. `net` now sets `DISABLE_CERT_CHAIN_BUILDING` in that mode only.
WinHTTP's first request dropped from 24-33 to 16-22 ms (ours: 7-11 ms), and its
handshake cycles fell 40-59%. Its 64-way cost did not change. The numbers above
and the first-request row below are the fair ones (`bench/H3_RESULTS.md`,
"WinHTTP: per-process options, and a fair TLS comparison"). No other per-process
WinHTTP option, manifest setting or heap call measured lowers WinHTTP's HTTP/3
cost (same section).

**Why not MsQuic:** Windows ships no user-mode `msquic.dll` (only
`drivers\msquic.sys` for http.sys), so it would be a shipped DLL (the
bench binary that loads it is +631 KB), 36 threads, 17.8 MB private in the handshake test and 14.6 ms
startup when loaded eagerly. Loading it on first HTTP/3 use fixes only the
start.

**Why our own QUIC is small enough:** SChannel already does the TLS 1.3
handshake in QUIC mode (`ISC_REQ_MESSAGES`, transport parameters as a generic
extension, traffic secrets per epoch: the calls MsQuic's SChannel backend
makes), BCrypt the crypto, rt the reactor and timers. Ours is the transport
(packet spaces, ACK ranges, RFC 9002 loss recovery and PTO with the client
anti-deadlock probe, NewReno, flow control, Retry, peer key update,
idle / close) and HTTP/3 framing: ~4,000 lines of code (non-blank,
non-comment, tests excluded).

Loopback against `bench-h3-server` (quinn + h3), h3 group, 5 runs, medians,
all columns in one run (`bench/H3_RESULTS.md`, 2026-11-21; native = the
Winsock build):

| | net-h3 (WinHTTP) | native-h3 (ours) | MsQuic | quinn |
|---|---:|---:|---:|---:|
| first request, ms from `main` | 29.6 (21.8 fair\*) | **7.9** (7.1\*) | 30.1 | 34.6 |
| sequential, cycles/op | 316k | **134k** | 178k | 154k |
| sequential, req/s | 5.7k | **13.5k** | 10.4k | 12.5k |
| sequential, p50 / p99 µs | 168 / 276 | 69 / **128** | 83 / 207 | **61** / 312 |
| sequential, private / threads | 3.8 MB / 8 | **1.4 MB / 8** | 2.4 MB / 36 | 1.5 MB / 19 |
| 64-way, cycles/op | 668k | 201k | **131k** | 195k |
| 64-way, req/s | 16.5k | 31.0k | **37.2k** | 26.0k |
| 64-way, private at burst end / settled | 35.4 / 11.9 MB | 11.5 / 7.9 MB | 7.3 MB | **2.6 MB** |
| 64-way, threads | 72 | 23 | 36 | **19** |
| 10 MB download, MB/s | 340 | 469 | 484 | **535** |
| handshakes/s (new connection per GET) | 181 | 411 | 396 | **954** (0-RTT) |
| handshake p99 µs | 14,172 | 3,995 | 4,238 | **3,682** |
| 64-way through 2% loss, cycles/op | 663k | 143k | **129k** | 141k |
| 10 MB through 2% loss, MB/s | 27.8 | 28.2 | 24.4 | **28.4** |
| 10 MB with NAT rebinding, MB/s | 38.0 | **52.8** | 33.4 | 41.8 |
| binary | (in winhttp.dll) | +125 KB harness.exe | +~600 KB DLL | 2.8 MB bench exe |

\* Re-measured with WinHTTP's chain build off in insecure mode (fair; 7-run
pair, a later machine state). The handshake rows of this table predate the
change. In that pair, WinHTTP h3 handshake cycles fell 2.77M -> 1.39M per op,
plus 7.4M in the System process; its p50 stayed at 7.5-8.3 ms.

harness.exe `--features winsock`: 786,944 -> 912,896 bytes (909,312 on the
rebased tip); `bcrypt.dll` is delay-loaded, and since 2026-11-21 so are
`ws2_32`, `secur32` and `crypt32` (no socket or SChannel DLL at start).

**Second round (2026-11-21, commits after 55d6114):** hardening, interop,
performance. Paired against 55d6114, 7 runs (`bench/H3_RESULTS.md`, last
h3 section; a slower machine state than the table above, so compare
ratios):

| | native-h3 before | native-h3 now | MsQuic | quinn |
|---|---:|---:|---:|---:|
| sequential, cycles/op | 227k | **151k** (-34%) | 225k | 173k |
| sequential, p50 / p99 µs | 135 / 563 | 81 / **399** | 107 / 468 | **71** / 396 |
| 64-way, cycles/op | 177k | **101k** (-43%) | 147k | 168k |
| 64-way, context switches/op | 4.3 | **1.8** | 3.2 | 2.3 |
| 64-way through 2% loss, cycles/op | wedged | **85k** | 113k | 130k |
| 10 MB download, cycles/op | 54.5M | **49.7M** | 60.4M | 110M |
| SSE stream, cycles/op | 385 | **300** | 354 | 537 |
| handshake, cycles/op | 1.70M | 1.72M | 2.46M | 2.33M |
| binary (`--features winsock`) | 909,312 B | 915,968 B | | |

What changed, each measured alone (5 runs, previous commit as base):
1-RTT ACKs follow RFC 9000 §13.2.1 (at once on a second eliciting
packet, a gap, or while a stream is still arriving; a lone packet that
ended a stream waits up to 20 ms and the next request carries the ACK):
seq -18%; one flusher at a time, datagrams sent outside the connection
lock (requests issued together share packets instead of one datagram,
one AEAD and one syscall each): 64-way -45%, 64-way under loss -36%;
UDP receive offload (`UDP_RECV_MAX_COALESCED_SIZE` + `WSARecvMsg`): 10 MB
-14% cycles, 536 -> 642 MB/s; ACK processing in one merge pass and no
bookkeeping of ACK-only packets (neutral on loopback, bounds a download's
memory); DPLPMTUD with one probe to 1452 B (neutral here: downloads and
small requests are sized by the server; live, Google / CloudFront / Caddy
/ LiteSpeed adopt 1452, Cloudflare 1350 and Meta 1404 by their
`max_udp_payload_size`). Size: the hardening cost ~13 KB, the reassembly
buffer on a sorted `Vec` instead of a `BTreeMap` and the peer's uni
streams in a `Vec` took 15.9 KB back.

**Hardening.** Xorshift tests in the repo's style feed every parser
random and mutated input (headers, varints, packet numbers, frames,
transport parameters, QPACK, HTTP/3 frame streams, SETTINGS) and feed a
connection authenticated packets of plausible-then-hostile frames; Kani
proofs for varints, headers, packet numbers and frames sit beside the
hpack / h1 / h2 ones (like those, not run from this host: Kani needs
Linux / macOS and the module is Windows-only). Found and fixed: a stream
range lost twice (PTO probes requeue without removing) and acknowledged
through its other copy underflowed `off - tx_base` (debug panic, release
out-of-bounds slice) — and a reset stream could retransmit a late-lost
range from its cleared buffer; overlapping out-of-order segments were
held in full (gigabytes inside a 1 MB window): segments are now disjoint,
holes capped at 128, a frame that would open the 129th leaves its packet
unacknowledged; QPACK capped the encoded section only (static references
decoded to 76x): the decoded size is held to the announced limit;
abandoned or reset streams never returned the bytes the peer sent after
our cancel to MAX_DATA, so enough cancelled downloads stalled a
connection: the receive half lingers, discarding and crediting, until the
final size is known; a huge ACK delay before confirmation overflowed a
`Duration` (panic); STOP_SENDING dropped the response (RFC 9114 §4.1.1:
only the request body stops); RESET_STREAM resent after its stream was
forgotten said final size 0. Added: final-size checks, frame-type /
packet-type rules, empty packets, key update before confirmation, stream
and data limits (2^60 / 2^62), duplicate / mis-sized transport
parameters, the fixed bit, connection-ID lengths, a changed server SCID,
packet numbers below the tracked ACK ranges, Version Negotiation that
must echo our ID and not list v1, stateless reset detection (it used to
take the 30 s idle timeout), NEW_CONNECTION_ID tracking with
`retire_prior_to` (moves to a newer ID, sends RETIRE_CONNECTION_ID,
CONNECTION_ID_LIMIT_ERROR past 2), and the HTTP/3 control-stream rules
(SETTINGS first and once, critical streams, push frames, GOAWAY IDs).
Amplification (3x before validation) binds the server; the client side of
it, padding every Initial datagram to 1,200 B and the anti-deadlock
probe, was already in place. Fable and Codex reviewed the hardening
design: both pushed for honouring `retire_prior_to` rather than keeping
the handshake ID, Fable for "refuse only frames that open a new hole"
(so filling holes never stalls) and 128 rather than 64 holes, Codex for
checking the reset token on any undecryptable datagram.

**Interop** (`quic::live::interop_public_servers`, ignored by default):
20 public servers pass a raw HTTP/3 GET — Cloudflare, Google, YouTube,
Meta, Instagram, Bing, nginx, LiteSpeed, h2o, Fastly, Akamai, CloudFront,
Amazon, Caddy and interop.seemann.io (quic-go), HAProxy, aioquic, ngtcp2,
picoquic. Found: aioquic's flight made SChannel hold EncryptedExtensions
back and hand the transport parameters out on a later 9-byte call, past
a buffer sized from that call (`SEC_E_EXT_BUFFER_TOO_SMALL`): it is sized
by all handshake input now. www.apple.com and www.microsoft.com (Akamai
edges) answer SChannel's QUIC ClientHello with TLS `internal_error` and
aws.amazon.com with `handshake_failure`; MsQuic on SChannel fails the same
way, so it is the ClientHello SChannel builds, not our transport: those go
to TCP at once (199 ms to a response). `live_winsock_http3_and_udp_fallback`
checks the client end to end: h3 from real origins, a UDP path nobody
answers on TCP within the 2 s budget once and penalized after (67 ms).

**Rejected in this round:** receiving outside the lock too (64-way a
little better, 10 MB +30% and handshake +12% context switches); pacing
(requests and ACKs stay inside the initial window; Fable agreed); 0-RTT:
SChannel's QUIC mode exposes no early or resumption secret, so there is no
safe way to it from here (MsQuic offers 0-RTT only on its OpenSSL build).
UDP send offload was not done in this round (only uploads would gain); it
came in the follow-up round (`bench/H3_RESULTS.md`, "Winsock follow-up round").

The TLS handshake rate is SChannel's (quinn with rustls resumes with 0-RTT;
SChannel's QUIC mode has no 0-RTT).

**Bugs found on the way, fixed by design:** a request whose inline send was
the only packet in flight waited for the driver's stale timer when that
packet was lost (no PTO armed until the idle timeout). The timer now lives
in the shared state and a requester pulls it in (`Sleep::reset` to an earlier
deadline re-keys it and keeps the driver's waker): no driver wake per
request. The bench server's h3 crate sends GOAWAY with the last *accepted*
stream ID (an off-by-one); sent requests now wait for their answer or reset.
A request that was sent is replayed only with proof the server did not
process it: no answer and a stream strictly above the GOAWAY ID, or an
explicit `H3_REQUEST_REJECTED`. At the ID itself is not proof (it may be the
last one accepted); a request never sent always may go again.

**Known gaps, in order:** SChannel's ClientHello is refused by some Akamai
edges (TCP serves them); DPLPMTUD tries one size (1452) and no search
above it; no 0-RTT (SChannel); no migration
(one connected socket, zero-length connection ID); no ECN; we never
initiate a key update (AES-GCM's 2^23-packet limit per phase is far beyond
agent sessions); one connection per origin; ~132 KB of code at opt-level 3.
A failed handshake still falls back to TCP within the QUIC handshake
budget and the core penalizes the origin; the quic-interop-runner cases
(resumption, key update, migration) are not run.

**h2 vs h3 by stack (2026-11-21, `bench/H3_RESULTS.md`, "HTTP/2 vs
HTTP/3 by stack"):** the 2x2 matrix, 9 paired runs with A/A twins.

| cycles/op (or as noted) | WinHTTP h2 | WinHTTP h3 | Winsock h2 | Winsock h3 |
|---|---:|---:|---:|---:|
| first request, ms | 25.0 | 29.7 | 8.1 | **7.0** |
| sequential | 434k | 374k | 149k | **122k** |
| 64-way from cold / connections | 346k / 60 | 532k / 58 | 101k / 31 | **80k / 1** |
| 64-way bursts, 50 ms apart | 648k | 883k | **167k** | 200k |
| 10 MiB download, MB/s | 351 | 416 | 196 | **531** |
| 10 MiB upload, MB/s | **791** | 4.6 | 457 | 230 |
| SSE, cycles/event | 254 | 231 | **179** | 259 |
| new connection per GET, p50 µs | 2,693 | 5,315 | **2,037** | 2,350 |

Winsock wins every request / response and memory cell on both
protocols. WinHTTP's h3 is worse than its h2 nearly everywhere (no
multiplexing, 2x handshake latency, uploads at ~5 MB/s): the default
build should not prefer or race h3. On Winsock, h3 equals h2 on CPU for
request / response, wins cold concurrency (one connection) and loses
streams (SSE 1.4x) and uploads (7-9x cycles: one AEAD + one `WSASendTo`
per packet, no send offload yet), so h2 stays the default preference
with h3 by hint / Alt-Svc, raced against TCP; preferring h3 outright
waits for batched sends + USO. Found and fixed on the way: a quadratic
QUIC send buffer (10 MiB POST 4 -> 240 MB/s) and a lost driver wake that
stalled paused h2 bodies for the 30 s stall probe. Sizes: harness.exe
524,800 B default, 915,968 B Winsock; own QUIC + HTTP/3 is ~122 KB of
that, h2 + HPACK ~45 KB (cargo-bloat).

**h2 vs h3 under loss is not measured yet, deliberately.** The loss front
drops UDP only; its TCP relay copies bytes. Without admin rights there is no
way to drop real TCP segments here (WinDivert / clumsy need a driver, no
netem, WSL is not installed and installing it needs admin). The options
that remain each measure something else: a model of TCP recovery (chop the
stream into segments, delay what follows a "lost" one) reports the recovery
time it was given; tunnelling the stream through a userspace TCP stack over
the same lossy UDP channel (smoltcp) measures smoltcp, whose sender ignores
SACK, has no RACK / TLP and floors RTO at 1 s (`RTTE_MIN_RTO`), where
Windows' and Linux' senders have all three and a 200-300 ms floor: every
multi-loss window would cost h2 a second, a result about 1990s TCP.
**Plan:** WSL2 (one-time admin install), the h2/h3 server inside it, `tc
netem loss 2% delay 10ms` on its interface, both clients connecting to the
VM address: real Linux senders for TCP (SACK, RACK-TLP, CUBIC) and QUIC
(quinn) through the same impairment, with the same added RTT (at ~0 RTT
loss is nearly free for both and the result reduces to timer floors).

## 8. Winsock: a close-delimited HTTPS body needs `close_notify`

**State (2026-11-22):** an HTTP/1.1 response over TLS with neither
`Content-Length` nor chunked framing ends cleanly only on the server's
`close_notify`. A bare TCP FIN fails the body (`Protocol`, after every byte
that came). The other framings, plain HTTP, h2 and WebSockets are unchanged.
A stream that ends inside a TLS record is an error whatever the framing.

**Options weighed:** (a) strict, as above; (b) lenient, a bare FIN ends the
body (the old behaviour; Chromium, curl with OpenSSL 3's
`SSL_OP_IGNORE_UNEXPECTED_EOF`); (c) lenient with a flag on the response.

**Why strict:** RFC 9112 §9.8 counts such a response complete only after
the closure alert, and this is the one framing where nothing else can show
a truncation: anyone on the path can forge the FIN (RFC 8446 §6.1 gives
`close_notify` this purpose). The core already promises that a truncated
response is never a success on any backend (`reactor.rs`); (b) would break
that promise for this framing. The cost is small: it takes a close-delimited
HTTPS response *and* a server that skips `close_notify`, and the caller
still gets every byte before the error. A flag (c) adds API and leaves every
caller to enforce completeness. The first recommendation was (b), for
parity with WinHTTP; both second opinions (Codex, Fable) chose (a) on the
reasons above, and they hold up.

**Divergence:** WinHTTP's handling of a bare FIN here is not documented and
is believed lenient, so the default and Winsock builds may differ on such a
server; curl's backend depends on its TLS library and version.

## 9. Winsock: the next address after a failed attempt (RFC 8305)

**State (2026-11-22):** `tcp::connect_any` starts an address, then the next
one 250 ms later (the Connection Attempt Delay) while the first is still
pending. Once an attempt fails, the next address is due 100 ms (the delay's
recommended floor) after the last start, or at once if that has passed; a
start that fails before anything went out (no route) moves on at once. With
nothing in flight the next address starts at once, as before.

**Options weighed:** (a) keep the full delay while anything is in flight;
(b) start the next address as soon as any attempt fails; (c) as built:
bring the next start forward to the floor on a failure.

**Why (c):** a failed attempt has left the race, so the full delay only
holds the next address back (b's point, and the first recommendation).
Codex argued for keeping a floor: RFC 8305 §5 paces attempts (250 ms
recommended, 100 ms minimum, 10 ms hard floor) and does not ask for an
immediate retry, and curl keeps its stagger while another attempt is
active; with many fast refusals (b) bursts a SYN per address. Fable chose
(b) on the same "dead attempt" reasoning and noted that synchronous start
failures burnt a whole slot; (c) keeps that (they move on at once) and the
pacing. The connect budget bounds the whole race either way. Tested on the
pacing model (`Pacing`); a loopback end-to-end test cannot tell the options
apart (a refused loopback connect takes ~2 s on Windows: SYN retries).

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
