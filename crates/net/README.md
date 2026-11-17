# `net`

OS-native HTTP / WebSocket client. Default builds stay on system stacks — no rustls in the resolve graph.

| Target | Stack | Notes |
|--------|--------|--------|
| Apple | `NSURLSession` | H2/H3 prefs, cookies, proxy, `networkServiceType` ← `network_qos` |
| Windows | WinHTTP | Lazy session, connect-handle cache, Auto H2+H3 |
| Linux | `dlopen` libcurl | One multi + reactor thread per client (HTTP and WebSocket), share SSL/cookie |
| Android | HttpEngine JNI (DEX shim) → `HttpURLConnection` fallback | Shared worker pool; no WebSocket (no OS client) |

## Features (no regressions)

- **SSE** — portable `Response::events()` / `SseStream` over `BodyStream` on every OS.
- **HTTP/2 / HTTP/3** — wired where the OS stack allows (`http_version` Auto/Http3).
- **WebSocket** — Apple, Windows, Linux (curl ≥ 7.86). Android returns `NetError::Unsupported`.
- **Cancellation** — dropping the `send` future, the `Response` or its `BodyStream` cancels the OS transfer.
- **Backpressure** — `body_high_water` / `body_low_water` pause / resume the OS read.

## OS-specific knobs

One pattern on every target (mirrors `rt::Builder::platform`):

```rust
let client = net::Client::builder()
    .platform(|p| p.tcp_keepalive(false)) // net::os::linux::ClientOptions on Linux
    .build()?;
let req = net::Request::get(url)
    .options(net::RequestOptions::new().platform(|p| p.forbid_reuse(true)));
```

`net::os::{apple, windows, linux, android}` hold the per-target `ClientOptions` / `RequestOptions`.

## Binary size

No rustls / hyper / tokio on any target.

## Android shim

`build.rs` compiles `Shim.java` with the local SDK (`ANDROID_HOME` + `javac`), or copies `NET_ANDROID_DEX=/path/shim.dex`. Without either it warns and builds without HttpEngine (requests use `HttpURLConnection`). It never downloads anything.

## Network-transfer QoS

`ClientBuilder::network_qos(qos::Qos::Utility)` (default) maps to:

- Apple session queue `NSQualityOfService` + `NSURLRequest.networkServiceType`
- curl / WinHTTP / Android worker threads via `qos::apply`

Prefer `Utility` for background sync, `UserInitiated` for user-visible fetches.

## Caching

| Behavior | Apple | Windows / Linux |
|----------|-------|-----------------|
| `Off` (default) | ephemeral / reload | no client cache (curl has none) |
| `BestEffort` | shared URL cache + protocol policy | same as `Off` on Linux |

## Cold start

`Client::new` / `PlatformClient::new` do **not** start curl reactors, WinHTTP sessions, or NSURLSession until the first `send` / `connect_ws`. Android HttpEngine stays lazy behind the JNI engine mutex.

## Ownership

FFI callback contexts use workspace `lease` (WinHTTP / JNI) or an owned box keyed by transfer id (curl). OS handles keep `Drop` wrappers.

## Parallelism & concurrency

One `Client` (`Clone + Send + Sync`) fans out many in-flight requests:

```rust
let client = net::Client::builder()
    .network_qos(qos::Qos::UserInitiated)
    .build()?;

let a = rt::spawn({
    let c = client.clone();
    async move { c.send(net::Request::get("https://example.com")).await }
});
let b = rt::spawn({
    let c = client.clone();
    async move { c.send(net::Request::get("https://www.rust-lang.org")).await }
});
let (ra, rb) = (a.await?, b.await?);
```

| Layer | Role |
|-------|------|
| OS stack | Connection reuse + HTTP/2–3 multiplexing (not HTTP/1.1 pipelining) |
| `net` | Shared session / curl multi / WinHTTP connect cache / Android worker pool |
| `rt` | `spawn` / `spawn_blocking` / `Builder::qos` for CPU scheduling |
| `qos` | Maps Utility / UserInitiated onto GCD / priority / nice |

See `examples/rt_parallel.rs`. Tune Apple host parallelism with `http_maximum_connections_per_host`, curl with `max_connects`.

**Backend notes under load**

- Apple: many tasks in flight; one serial delegate queue keeps per-task data ordered.
- Windows: connect-handle cache is exclusive per host:port for the life of a transfer (parallel same-host opens extra connects; H2 mux is per-request handle).
- Android: HttpEngine + worker pool are process-wide; prefer not mixing cookie on/off across concurrent clients on one JVM.
