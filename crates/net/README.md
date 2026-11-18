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
- **HTTP/2 / HTTP/3** — wired where the OS stack allows (`http_version` Auto/Http3,
  `h3_hints`, `alt_svc_dir`; see below).
- **WebSocket** — Apple, Windows, Linux (curl ≥ 7.86). Android returns `NetError::Unsupported`.
- **Cancellation** — dropping the `send` future, the `Response` or its `BodyStream` cancels the OS transfer.
- **Backpressure** — `body_high_water` / `body_low_water` pause / resume the OS read.

## Options and policies

`ClientOptions` is the builder. Portable fields come first; OS knobs are
`#[cfg]`-gated fields with setters on the same struct (no closures, no
per-OS modules):

```rust
let client = net::Client::builder()
    .timeout(Duration::from_secs(30))           // total: core rt timer on every OS
    .connect_timeout(Duration::from_secs(5))    // native connect deadline
    .redirects(net::Redirects { max: 5 })       // 0 = never follow
    .decompress(true)                           // native decoding, headers normalized
    .build()?;
#[cfg(target_vendor = "apple")]
let client = net::Client::builder().waits_for_connectivity(true).build()?;
let req = net::Request::get(url).options(net::RequestOptions::new().skip_cookies(true));
```

Every consumer-visible semantic is defined once in core (`policy.rs`) and mapped
onto the native mechanism per backend (table at the top of `platform/mod.rs`):
`Timeouts { total, connect, idle }`, `Redirects`, `decompress`, `HttpVersionPref`
(`Auto` = HTTP/2 + HTTP/3 only for known-h3 origins, see below), `User-Agent` / header validation, proxy parsing (`ProxyOptions::custom`),
WebSocket scheme / close-code rules, and the `NetError` taxonomy
(`Timeout { phase }`, `Dns`, `Connect`, `Tls`, `TooManyRedirects`, `BodyLimit`,
`Cancelled`, `Io` (errno / Win32), `Backend { domain, code }`).

## HTTP/3 discovery

`Auto` uses QUIC only for origins known to support it, so UDP-hostile
networks never pay a handshake timeout. Known = `h3_hints` (user list,
honoured natively everywhere) + `Alt-Svc`, stored where the OS already
keeps it:

| OS | Who remembers `Alt-Svc: h3` | Persisted with `alt_svc_dir` |
|---|---|---|
| Apple | CFNetwork (per session); hints → `assumesHTTP3Capable` | CFNetwork's own |
| Android | `HttpEngine` (Cronet, incl. broken-QUIC tracking); hints → `addQuicHint` | `setStoragePath` + `HTTP_CACHE_DISK_NO_HTTP` |
| Windows | core cache (WinHTTP ignores `Alt-Svc`) → `WINHTTP_PROTOCOL_FLAG_HTTP3` | `alt-svc.txt`, read on first request, written on drop |
| Linux | core cache → `CURL_HTTP_VERSION_3` (h3 raced with TCP) | same file |

curl's own `CURLOPT_ALTSVC` is not used: its cache lives in each easy handle
(no `CURLSH` lock type), is re-parsed from the file on every set and written
on every `curl_easy_cleanup` — per-request file I/O that one shared core
cache avoids. A relative `alt_svc_dir` is placed under the per-user cache
(`%LOCALAPPDATA%`, `$XDG_CACHE_HOME` / `~/.cache`, `Context.getCacheDir()`).

```rust
let client = net::Client::builder()
    .h3_hint("https://cdn.example.com")
    .alt_svc_dir("my-app") // opt-in persistence; default is memory only
    .build()?;
```

## Binary size

No rustls / hyper / tokio on any target.

## Android shim

`build.rs` compiles `Shim.java` with the local SDK (`ANDROID_HOME` + `javac`), or copies `NET_ANDROID_DEX=/path/shim.dex`. Without either it warns and builds without HttpEngine (requests use `HttpURLConnection`). It never downloads anything.

## Network-transfer QoS

`ClientOptions::network_qos(qos::Qos::Utility)` (default) maps to:

- Apple session queue `NSQualityOfService` + `NSURLRequest.networkServiceType`
- curl reactor / Android worker threads via `qos::set_current` (one Android pool per QoS)
- Apple `Background` also sets `discretionary` (OS defers to Wi-Fi / power)

Prefer `Utility` for background sync, `UserInitiated` for user-visible fetches.

## Data cost (metered / data saver)

`allows_expensive` / `allows_constrained` are portable (`None` = auto):
expensive networks are allowed; constrained ones (the user asked to save
data) are skipped by `Qos::Background` clients, as the OSes' own background
transfer services do. Foreground clients use every network unless told not to.

| OS | Expensive | Constrained | Enforcement |
|---|---|---|---|
| Apple | cellular / hotspot | Low Data Mode | `NSURLSessionConfiguration` (native; waits under `waits_for_connectivity`) |
| Windows | metered (fixed / variable cost) or roaming | near / over data limit | `GetNetworkConnectivityHint` at request start (~1 µs), only while something is denied |
| Android | `isActiveNetworkMetered` | Data Saver (`getRestrictBackgroundStatus`, per app) | JNI query at request start, only while something is denied |
| Linux | — | — | no cheap signal: always allowed |

A denied request fails with `NetError::Connect`. Nothing polls and nothing
registers for change notifications.

## Caching

No portable cache knob: Apple has `url_cache` (default off → ephemeral session);
Windows and Linux never cache.

## Cold start

An idle `Client` holds no thread, timer or wakeup: `Client::new` does **not** start curl reactors, WinHTTP sessions, or NSURLSession until the first `send` / `connect_ws`. Android HttpEngine stays lazy behind the JNI engine mutex.

## Ownership

FFI callback contexts are plain `Arc::into_raw` / `from_raw` (JNI, WinHTTP) or an owned box keyed by transfer id (curl). OS handles keep `Drop` wrappers.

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

See `examples/rt_parallel.rs`. Tune per-host parallelism with the portable `max_connections_per_host`.

**Backend notes under load**

- Apple: many tasks in flight; one serial delegate queue keeps per-task data ordered.
- Windows: connect-handle cache is exclusive per host:port for the life of a transfer (parallel same-host opens extra connects; H2 mux is per-request handle).
- Android: HttpEngine + worker pool are process-wide; prefer not mixing cookie on/off across concurrent clients on one JVM.
