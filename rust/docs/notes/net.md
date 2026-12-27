# net: implementation notes

Behaviour reference: reference/net-core.md and reference/net-backends.md.
CRATES.md §net wins where they differ.

## Layout

- Pure (no OS calls): `altsvc::Table`, `policy`, `url`,
  `http` (methods, status, headers), `ws` close rules, `util` head
  parsing and the id `Table`, `platform/curl/gate.rs`.
- Exchange bridge: `exchange.rs` (head slot, body queue, flow control,
  cancel). `transport.rs` is the public
  backend contract (`Transport`, `WsTransport`, `ChunkSender`,
  `BodyControl`, `Prepared`), with a who-calls-what table in its docs.
- Shell: `platform/curl` (Linux, dlopen), `platform/windows` (WinHTTP),
  `platform/apple` (NSURLSession), `platform/unsupported` (others).
- Every deadline is an `rt::Instant`, so it runs on virtual time under `rt::sim`.

## Deliberate changes from the reference

- Own `http` types and `Url` instead of the `http` crate, which stays as the
  dev-only oracle: the properties compare the two on arbitrary input. Ours
  also refuses an empty scheme, an empty host, a repeated `@` and ports past
  65535.
- WebSockets do what the Responses API needs: text out, any message in, closed
  when dropped. `Transport::connect_ws` defaults to `Unsupported`.
- The OS stack loads with the first request; `Client::warm_up` loads it ahead
  of time on the blocking lane (the app does when typing starts).

- `ClientOptions::transport(Arc<dyn Transport>)` installs any backend (the
  simulator's scripted servers); the platform backends implement the
  same trait.
- `Transport::learns_alt_svc` replaces the per-platform cfg that decided
  whether the core learns HTTP/3 from `Alt-Svc`.
- Windows: WinHTTP only (no Winsock/QUIC stack).

## libcurl backend

One reactor thread per client (512 KiB stack, `rt::linux::spawn_thread`), started
on first use. Commands wait in a mailbox under one lock together with the
multi's wakeup pointer: only the first command of a batch calls
`curl_multi_wakeup`, a turn takes the whole batch, and a mailbox closed by an
ending reactor refuses the rest. Transfers live in a `Table` sorted by id;
`ws::Sockets` owns everything about WebSockets.
The core follows redirects (`wire::next_hop`, a new easy per hop).
Backpressure: `write_cb` returns `CURL_WRITEFUNC_PAUSE` once the window is
full; `BodyControl::set_paused(false)` posts `Flow`, which unpauses.
Head over 256 KiB or 1024 fields fails the exchange. Timeout phase:
`PREREQFUNCTION` (curl ≥ 7.80) says whether the hop was connected.
WebSockets: `CONNECT_ONLY = 2` + `curl_ws_*`, the handshake bounded by the
connect timeout, received messages kept in an inbox (cancel-safe `recv`).

Loopback tests (`platform/curl/tests.rs`) cover chunked SSE streaming,
redirects with credential stripping, backpressure on an 8 MiB body,
cancel on drop, the idle timeout, refused connections, oversized
heads. `tests/websocket.rs` runs the sockets on whatever stack the host has.

## WinHTTP backend

A handle's notifications go to one `ffi::Notified` context: `ffi::attach`
lends WinHTTP a count of it, which comes back with `HANDLE_CLOSING`. A
WebSocket upgrade is a `Transfer` like any request, until its 101 gives a
socket. A transfer keeps its request until the response head: from then on
WinHTTP does not read the body (`WinHttpSendRequest`), and a reply may take
minutes. `tests/http.rs` checks both on loopback.

## Verification

`src/verify.rs` holds the §8 properties (`prop_*`), bolero harnesses
(L1/L2) and Kani proofs (L4): line splitting, redirect decision, status
line, status codes, URL authority, `parse_u64`, penalty bounds, `read_len`,
the id table.
