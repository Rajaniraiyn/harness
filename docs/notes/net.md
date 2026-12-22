# net: implementation notes

Behaviour reference: reference/net-core.md and reference/net-backends.md.
CRATES.md §net wins where they differ.

## Layout

- Pure (no OS calls): `sse`, `frames`, `altsvc::Table`, `policy`, `url`,
  `codec`, `ws` close rules, `util` head parsing, `platform/curl/gate.rs`.
- Exchange bridge: `exchange.rs` (head slot, body queue, flow control,
  cancel, total deadline on `rt` timers). `transport.rs` is the public
  backend contract (`Transport`, `WsTransport`, `ChunkSender`,
  `BodyControl`, `Prepared`), with a who-calls-what table in its docs.
- Shell: `platform/curl` (Linux, dlopen), `platform/windows` (WinHTTP),
  `platform/apple` (NSURLSession), `platform/unsupported` (Android and others).
- `rtx.rs` re-exports the slice of `rt` used: every deadline is an
  `rt::Instant`, so it runs on virtual time under `rt::sim`.

## Deliberate changes from the reference

- `ClientOptions::transport(Arc<dyn Transport>)` installs any backend (the
  simulator's scripted servers); the platform backends implement the
  same trait.
- `Transport::learns_alt_svc` replaces the per-platform cfg that decided
  whether the core learns HTTP/3 from `Alt-Svc`.
- Windows: WinHTTP only (no Winsock/QUIC stack). Android: `Unsupported`.

## libcurl backend

One reactor thread per client (512 KiB stack, `qos::set_current`), started
on first use; `mpsc` commands + `curl_multi_wakeup`; `curl_multi_poll`.
The core follows redirects (`policy::next_hop`, a new easy per hop).
Backpressure: `write_cb` returns `CURL_WRITEFUNC_PAUSE` once the window is
full; `BodyControl::set_paused(false)` posts `Flow`, which unpauses.
Head over 256 KiB or 1024 fields fails the exchange. Timeout phase:
`PREREQFUNCTION` (curl ≥ 7.80) says whether the hop was connected.
WebSockets: `CONNECT_ONLY = 2` + `curl_ws_*`, the handshake bounded by the
connect timeout, received messages kept in an inbox (cancel-safe `recv`).

Loopback tests (`platform/curl/tests.rs`) cover chunked SSE streaming,
redirects with credential stripping, backpressure on an 8 MiB body,
cancel on drop, total / idle timeouts, refused connections, oversized
heads, a stalled WebSocket upgrade and a WebSocket echo + close.

## Verification

`src/verify.rs` holds the §8 properties (`prop_*`), bolero harnesses
(L1/L2) and Kani proofs (L4): line splitting, redirect decision, status
line, `parse_u64`, close codes, penalty bounds, `read_len`.
