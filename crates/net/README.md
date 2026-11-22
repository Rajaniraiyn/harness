# `net`

OS-native HTTP and WebSocket client with system TLS.

| Target | Stack | Notes |
|--------|--------|--------|
| Apple | `NSURLSession` | H3 prefs (`Http1` → `Unsupported`: no public h2 switch; `Response::version()` = `None` until task metrics report it once the body ends), cookies, proxy (plain HTTP proxies only: `https://` → `Unsupported`), `networkServiceType` ← `network_qos`; session invalidated when the last `Client` drops (live bodies / sockets finish first) |
| Windows | WinHTTP by default | `winsock-transport` uses Winsock and SChannel for HTTP/1.1, HTTP/2, WebSockets and HTTP/3 (own QUIC client: SChannel's QUIC-mode TLS 1.3, BCrypt packet protection, UDP on `rt`; see docs/DECISIONS.md §7). WinHTTP only resolves system proxies there. |
| Linux | `dlopen` libcurl | One multi + reactor thread per client (HTTP and WebSocket), share SSL/cookie; the reactor outlives the last `Client` until live bodies / sockets end; redirects HTTP(S) only; `https://` proxies need curl with HTTPS-proxy support (≥ 7.52), else `Unsupported`; unset connect timeout = 60 s (WinHTTP's default, not curl's 300 s) |
| Android | HttpEngine JNI (DEX shim) → `HttpURLConnection` fallback | One engine per engine-level config; shared worker pool; no WebSocket (no OS client) |

## Features

- **SSE and other framed bodies** — `Response::events()` (an `SseStream`) on every OS; any
  `FrameDecoder` frames a body with `BodyStream::frames` (`LineDecoder` for JSON Lines / NDJSON).
- **Codecs** — a wire format (JSON, …) plugs in as `Encode<T>` / `Decode<T>`:
  `Request::encoded`, `Response::decode`, `WsMessage::decode`. `net` has no serde dependency.
- **HTTP/2 / HTTP/3** — wired where the OS stack allows (`http_version` Auto/Http3,
  `alt_svc_dir`; see below).
- **WebSocket** — Apple, Windows, Linux (curl ≥ 7.86). Android returns `NetError::Unsupported`.
- **Cancellation** — dropping the `send` future, the `Response` or its `BodyStream` cancels the OS transfer.
- **Backpressure** — one internal window (256 KiB unread pauses the OS read, a quarter of it resumes), on every backend.

## Options and policies

`ClientOptions` is the builder: options are set through setters (the
deadlines also one at a time), and nothing reads them back. Its methods are the same on every target; an option with
no portable counterpart is a setter of the sealed `ClientOptionsExt` trait in
`net::windows` (`autologon`), `net::apple` (`waits_for_connectivity`,
`allows_cellular`, `url_cache`, iOS `multipath_handover`) or `net::android`
(`traffic_stats_tag`):

```rust
use std::time::Duration;

let client = net::Client::builder()
    .timeout(Duration::from_secs(30))           // total: core rt timer on every OS
    .connect_timeout(Duration::from_secs(5))    // native connect deadline
    .redirects(net::Redirects { max: 5 })       // 0 = never follow
    .decompress(true)                           // native decoding, headers normalized
    .build()?;
#[cfg(target_vendor = "apple")]
let client = {
    use net::apple::ClientOptionsExt as _;
    net::Client::builder().waits_for_connectivity(true).build()?
};
let req = net::Request::get("https://example.com/").options(net::RequestOptions::new().cookies(net::CookiePolicy::Skip));
```

The backends map the shared policies to native APIs. See
[`platform/mod.rs`](src/platform/mod.rs) for timeout, redirect, decompression,
proxy and protocol differences.

## HTTP/3 discovery

`Auto` uses QUIC only for origins known to support it, so UDP-hostile
networks never pay a handshake timeout (a caller that knows its server
speaks HTTP/3 uses `Http3`, which treats every origin as advertising it).
Under both, an origin whose QUIC attempt fell back to TCP on this network
stays on TCP until its penalty ends or the network changes. Known =
`Alt-Svc`, stored where the OS already keeps it:

| OS | Who remembers `Alt-Svc: h3` | Persisted with `alt_svc_dir` |
|---|---|---|
| Apple | CFNetwork (per session); `Http3` → `assumesHTTP3Capable` | CFNetwork's own |
| Android | `HttpEngine` (Cronet, incl. broken-QUIC tracking) | `setStoragePath` + `HTTP_CACHE_DISK_NO_HTTP` |
| Windows | core cache (WinHTTP ignores `Alt-Svc`) → `WINHTTP_PROTOCOL_FLAG_HTTP3`; Winsock build: our QUIC client (TCP fallback after the handshake budget) | `alt-svc.txt`, read in the background from client creation, written in the background on drop |
| Linux | core cache → `CURL_HTTP_VERSION_3` (h3 raced with TCP) | same file |

The core cache learns from the origin that actually answered (the backend
reports the URL after redirects) and only `h3` on that origin's own host
and port: WinHTTP's per-request flag and `CURL_HTTP_VERSION_3` dial QUIC at
the origin's authority, so `h3=":8443"` is not reachable through them. A
valid `Alt-Svc` without a usable `h3` withdraws the entry, like `clear`. The
file is merged with what other clients saved and replaced through a unique
temporary file. On Windows, QUIC attempts get a handshake budget of at
most 2 s, `Auto`-promoted ones included, before the request falls back to
TCP (WinHTTP's QUIC, or the Winsock build's own).

curl's own `CURLOPT_ALTSVC` is not used: its cache lives in each easy handle
(no `CURLSH` lock type), is re-parsed from the file on every set and written
on every `curl_easy_cleanup` — per-request file I/O that one shared core
cache avoids. A relative `alt_svc_dir` is placed under the per-user cache
(`%LOCALAPPDATA%`, `$XDG_CACHE_HOME` / `~/.cache`, `Context.getCacheDir()`).

```rust
let client = net::Client::builder()
    .alt_svc_dir("my-app") // opt-in persistence; default is memory only
    .build()?;
```

## Binary size

See the [fixed size-reference builds](../../bench/SIZE_RESULTS.md) for WinHTTP
and `winsock-transport` measurements.

## Android shim

`src/platform/android/shim.dex` is committed next to `Shim.java` and embedded with `include_bytes!` (no build script, no SDK needed to build). `tests/android_shim.rs` fails on every host when the dex is corrupt or older than `Shim.java`; regenerate it with `ANDROID_HOME=… cargo test -p net --test android_shim -- --ignored regenerate`.

Every `HttpEngine` call is in `Shim.java`, so `javac` checks it against `android.jar`. At run time only a missing `android.net.http` selects `HttpURLConnection`, once per process; any other setup failure is that request's error. The app `Context` is resolved when the `Client` is created; without one, creation fails with `Unsupported`.

- **Engines** are keyed by engine-level settings (`decompress` → Brotli, `http_version`, `alt_svc_dir`) and shared by the clients that match. An engine lives while a client that used it or a request on it does, then `HttpEngine.shutdown` runs on a short-lived thread (it may block; never under a lock, on the app's thread or on the engine's network thread). `Http1` builds an engine with HTTP/2 and QUIC off, `Http2` one with QUIC off. A storage directory belongs to the engine that uses it until that engine's shutdown returns; another engine naming it meanwhile runs memory-only.
- **Redirects** go through the shared policy at each hop on both paths. `HttpEngine` follows natively when the next hop needs no header change, else the request is re-issued. A 3xx that is not followed arrives without its body (`HttpEngine` cannot read one).
- **Cookies** use the app's `CookieHandler.getDefault()` when it set one, else a private `CookieManager` (`ACCEPT_ORIGINAL_SERVER`); `net` never installs or swaps the process handler. Cookies are read and stored with each hop's URL. `HttpURLConnection` applies an app-installed default handler by itself, so a cookie-off request (`use_cookies(false)` or `CookiePolicy::Skip`) on the fallback path fails with `Unsupported` when the app installed one, instead of sending its cookies.
- **Proxies**: `HttpEngine` has no proxy API, so `ProxyOptions::None` / `Custom` use `HttpURLConnection` (plain HTTP proxies only: an `https://` proxy fails `Client` creation with `Unsupported`; the bypass list is honored).
- **Timeouts**: `connect` / `idle` apply on `HttpURLConnection` only; `HttpEngine` has neither knob (`total` applies everywhere).
- **Traffic tags**: `traffic_stats_tag` goes on each `UrlRequest` (`setTrafficStatsTag`); the fallback sets and restores the worker thread's tag.
- **Runtime**: `JNI_OnLoad` (`System.loadLibrary`) or `net::android::register_runtime` (unsafe: raw `JavaVM*` + `Context`) provides the VM; otherwise it is found via `JNI_GetCreatedJavaVMs` (API 31+), and the context via `ActivityThread.currentApplication()`. Without a VM or a context, `Client` creation fails with `NetError::Unsupported`.

## Network-transfer QoS

`ClientOptions::network_qos` defaults to `qos::Qos::Default`: `net` adds no
scheduling intent, so transfers run at the class of whatever drives them (the
calling thread / `rt` runtime) and an interactive token stream is never
demoted. The same class means the same thing on every OS:

| Class | Apple | Windows | Linux | Android |
|---|---|---|---|---|
| `Default` | `NetworkServiceTypeDefault`, delegate queue infers its QoS | nothing | reactor thread inherits its creator's class | `MEDIUM` priority, workers inherit their creator's class |
| `Background` | `NetworkServiceTypeBackground` + queue QoS | LEDBAT socket hint (`TCP_PRIORITY_HINT` / `SIO_SET_PRIORITY_HINT`) | reactor thread `Background` | `IDLE` priority + `Background` workers |
| `Utility` | queue QoS | nothing | reactor thread `Utility` | `Utility` workers |
| `UserInitiated` / `UserInteractive` | `NetworkServiceTypeResponsiveData` + queue QoS | nothing | reactor thread class | `HIGHEST` priority + workers at the class |

Windows owns no transfer thread (Winsock runs on `rt`, `WinHTTP` callbacks
only wake `rt` tasks), so CPU class there is the runtime's (`rt::Builder::qos`).
`Background` also skips data-saver networks (below). Apple ignores
`discretionary` outside background-identifier sessions, so it is not set.

Mark deferrable traffic (sync, prefetch, telemetry) `Background`; leave
interactive traffic at `Default`.

## Data cost (metered / data saver)

`allows_expensive` defaults to `true`. With `constrained_networks` at its
default, `ConstrainedNetworks::Auto`, clients using `Qos::Background` skip
constrained networks and other clients use them.

| OS | Expensive | Constrained | Enforcement |
|---|---|---|---|
| Apple | cellular / hotspot | Low Data Mode | `NSURLSessionConfiguration` (native; waits under `waits_for_connectivity`) |
| Windows | metered (fixed / variable cost) or roaming | near / over data limit | `GetNetworkConnectivityHint` at request start (~1 µs), only while something is denied |
| Android | `isActiveNetworkMetered` | metered ∧ Data Saver (`getRestrictBackgroundStatus`, per app) | JNI query at request start, only while something is denied; an unreadable cost denies; the request is bound to the checked network |
| Linux | — | — | no cheap signal: always allowed |

A denied request fails with `NetError::Connect`. Nothing polls and nothing
registers for change notifications.

## Caching

No portable cache knob: Apple has `url_cache` (default off → ephemeral session);
Windows and Linux never cache.

## Cold start

An idle `Client` holds no thread, timer or wakeup: `Client::new` does **not** start curl reactors, WinHTTP sessions, or NSURLSession until the first `send` / `connect_ws`. Android HttpEngine stays lazy behind the JNI engine mutex.

## Concurrent requests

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
| `net` | Shared session (WinHTTP pools per session; Winsock build: own pool per origin) / curl multi / Android worker pool |
| `rt` | `spawn` / `spawn_blocking` / `Builder::qos` for CPU scheduling |
| `qos` | Maps Utility / UserInitiated onto GCD / priority / nice |

See `examples/rt_parallel.rs`. Tune per-host parallelism with the portable `max_connections_per_host`.

**Backend notes under load**

- Apple: many tasks in flight; one serial delegate queue keeps per-task data ordered.
- WinHTTP: bytes a declared `Content-Length` still owes are read directly (64 KiB, TLS 32 KiB; `WinHttpReadDataEx` where available); undeclared bodies (SSE, chunked) ask `WinHttpQueryDataAvailable` first, so a flushed event is delivered at once.
- Android: engines (one per engine-level config) are shared while a client or request holds them; worker pools are process-wide; cookies are per request.
