# `net`

OS-native HTTP / WebSocket client. Default builds stay on system stacks — no rustls in the resolve graph.

| Target | Stack | Notes |
|--------|--------|--------|
| Apple | `NSURLSession` | H2/H3 prefs, cookies, proxy, `networkServiceType` ← `network_qos` |
| Windows | WinHTTP | Lazy session, connect-handle cache, Auto H2+H3 |
| Linux | `dlopen` libcurl | Lazy multi reactor thread, share DNS/SSL/cookie |
| Android | HttpEngine / Cronet JNI | Shared worker pool; optional `android-dataplane` |

## Features (no regressions)

- **SSE** — portable `Response::events()` / `SseStream` over `BodyStream` on every OS.
- **HTTP/2 / HTTP/3** — wired where the OS stack allows (`http_version` Auto/Http3).
- **WebSocket** — kept on all backends; Win/Linux use one worker per connection (not per frame).

## Binary size

Default features: **no** rustls / hyper / tokio. Android rustls only with:

```toml
net = { version = "0.1", features = ["android-dataplane"] }
```

That path serves HTTP/1.1 over rustls. **HTTP/3 and WebSocket always fall back to HttpEngine.**

## Network-transfer QoS

`ClientBuilder::network_qos(qos::Qos::Utility)` (default) maps to:

- Apple session queue `NSQualityOfService` + `NSURLRequest.networkServiceType`
- curl / WinHTTP / Android worker threads via `qos::apply`

Prefer `Utility` for background sync, `UserInitiated` for user-visible fetches.

## Caching

| Behavior | Apple | Windows / Linux |
|----------|-------|-----------------|
| `Off` (default) | ephemeral / reload | `Cache-Control: no-cache` |
| `BestEffort` | shared URL cache + protocol policy | omit forced no-cache (server/CDN) |

## Cold start

`Client::new` / `PlatformClient::new` do **not** start curl reactors, WinHTTP sessions, or NSURLSession until the first `send` / `connect_ws`. Android HttpEngine stays lazy behind the JNI engine mutex.

## Ownership

FFI callback contexts use workspace `lease::{ArcCtx, BoxCtx}` — one named lease across WinHTTP / curl / JNI, not ad-hoc `into_raw` pairs. OS handles keep `Drop` wrappers (`PlatformClient`, `WsHandles`, curl easy freelist).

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

- Apple: many tasks in flight; delegate queue is bounded-concurrent (`pending` is mutexed).
- Windows: connect-handle cache is exclusive per host:port for the life of a transfer (parallel same-host opens extra connects; H2 mux is per-request handle).
- Android: HttpEngine + worker pool are process-wide; prefer not mixing cookie on/off across concurrent clients on one JVM.
