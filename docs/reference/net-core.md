# `net` portable core: reference for a rewrite

Source: `crates/net` of the reference harness (read-only clone). This file covers
the OS-independent core (`lib.rs`, `request.rs`, `response.rs`, `options.rs`,
`policy.rs`, `error.rs`, `sse.rs`, `frames.rs`, `codec.rs`, `ws.rs`, `altsvc.rs`,
`reactor.rs`, `util.rs`, `network.rs`, `platform/mod.rs`, `platform/curl_gate.rs`),
its tests, and the parts of `docs/` and `bench/` about it. The platform backends
are described only as far as the contract the core expects from them.

Crate identity: `net`, "OS-native HTTP/WebSocket client". Dependencies: `atomic-waker`,
`bytes`, `futures-core`, `http`, `memchr`, `qos` (workspace crate: scheduling classes),
`rt` (workspace async runtime). No serde, no TLS library, no HTTP library of its own
on the default builds. Per-OS: `objc2*`/`block2` (Apple), `dlopen2` (macOS + Linux
libcurl), `windows-sys` (+ optional `miniz_oxide` for `winsock-transport`),
`libloading` (Android JNI). Dev-deps: `futures-util`, `serde`, `serde_json`.
`[package.metadata.kani] flags = "--output-format=terse"`.

Feature: `winsock-transport` (Windows only) = own HTTP/1.1, HTTP/2, WebSocket over
Winsock + SChannel, own QUIC/HTTP/3; WinHTTP then only resolves system proxies.
Without it, WinHTTP does everything on Windows.

## 0. Architecture at a glance

| Layer | What | File |
|---|---|---|
| Public API | `Client`, `ClientOptions` (builder), `Request`, `Response`, `BodyStream`, `Frames`, `SseDecoder`/`SseEvent`, `LineDecoder`, `Encode`/`Decode`/`Text`, `WsConnection`/`WsMessage`, `NetError` | `lib.rs` + modules |
| Preparation | URL join/normalize, default headers, effective policies, HTTP/3 decision → `Prepared` | `lib.rs::Client::prepare` |
| Exchange bridge | One `Arc<Shared>` per exchange: head slot, chunk queue, backpressure, total deadline, cancel | `reactor.rs` |
| Policies | Timeouts, redirects (decision + RFC 3986 resolution), credentials, proxy parsing, decoded-header strip | `policy.rs` |
| Learned state | Alt-Svc cache + broken-HTTP/3 penalties + file persistence | `altsvc.rs` |
| Network generation | Process-wide `AtomicU64` bumped on default-network change | `network.rs` |
| Backends | cfg-selected concrete `PlatformClient` / `PlatformWebSocket` (no `dyn`) | `platform/*` |

| Target | Backend primitive |
|---|---|
| Apple | `NSURLSession` + serial delegate `NSOperationQueue` |
| Windows (default) | WinHTTP async callbacks |
| Windows (`winsock-transport`) | own h1/h2/WS over Winsock + SChannel, own QUIC h3, all on `rt`'s reactor |
| Linux | `libcurl.so` via `dlopen` (one multi handle + one reactor thread per client) |
| Android | JNI → `HttpEngine` `UrlRequest` (embedded DEX shim), fallback `HttpURLConnection` |
| other | `compile_error!("net: unsupported target")` |

Thread-safety guarantees (compile-time asserted): `Client`, `Response`, `BodyStream`,
`WsConnection`, `NetError` are `Send + Sync`; `send` / `connect_ws` futures are `Send`;
`BodyStream` and `ChunkSender` are `Unpin`. Futures/streams work on any executor; only
deadlines need `rt` timers.

Lock policy (`util::lock`): poisoned mutexes are recovered, never propagated. Release
builds are `panic = "abort"`, so every parser must be total (never panic on input).
OS callbacks run inside `rt::os_callback(f)` (contains panics, batches wakes).

## 1. Public API

### 1.1 `Client`

| Item | Behaviour |
|---|---|
| `Client::new() -> Result<Client, NetError>` | `ClientOptions::default().build()` |
| `Client::builder() -> ClientOptions` | defaults; finish with `.build()` |
| `Clone` | one `Arc<Inner>`; `Inner { backend: PlatformClient, options: Arc<ClientOptions>, defaults: HeaderMap, alt_svc: AltSvcCache }` |
| `Debug` | prints options (redacted default headers), `finish_non_exhaustive` |
| `async send(&self, Request) -> Result<Response, NetError>` | resolves at final head; body streams |
| `async connect_ws(&self, Request) -> Result<WsConnection, NetError>` | handshake bounded by `timeouts.total` |

Build (`with_options`):
1. `default_headers(options)`: `User-Agent` = `options.user_agent` or `"net/<CARGO_PKG_VERSION>"`
   (invalid → `Invalid("user agent …")`); each `default_header(name, value)` parsed
   (`Invalid("default header name …")` / `("default header value for …")`), marked
   sensitive if a credential name, `try_append` (overflow → `Invalid("too many default headers")`).
   Repeated default headers are appended (both kept).
2. Raw default-header strings are cleared from the stored options.
3. `base_url` checked: must parse as `Uri`, contain no `?`/`#`, have a non-empty host and
   scheme `http|https|ws|wss` (case-insensitive) → else `Invalid("base_url … must be an absolute http(s) / ws(s) URL with no query or fragment")`.
4. `PlatformClient::new(Arc<options>)` (backend unavailable → its error, e.g. no libcurl → `Unsupported`).
5. `AltSvcCache::new(&options)`: starts a background file load on `rt::spawn_blocking` when
   `alt_svc_dir` is set and the OS learns (Windows/Linux).

Cold start: an idle `Client` owns no thread, timer or wakeup. Backends start lazily on the
first `send`/`connect_ws` (curl reactor thread, `WinHttpOpen`, `NSURLSession`, Android engine).

`Client::prepare(req, kind)` (shared by `send` and `connect_ws`), in order:
1. If `base_url` set and `!has_scheme(url)`: `url = base.trim_end_matches('/') + ("/" unless path starts with '/') + path`.
   `has_scheme`: text before first `:` is `ALPHA *(ALPHA/DIGIT/+/-/.)` and the rest starts with `//`
   (`localhost:8080/x` and `a/b?u=http://x` are not schemes).
2. Truncate at first `#` (fragments never go on the wire).
3. `normalize_scheme`: HTTP requires `http|https` (else `Invalid("url … must be http(s)://")`);
   WebSocket accepts `ws|wss` as-is and maps `http→ws`, `https→wss` (else `Invalid("… must be ws(s):// or http(s)://")`). Case-insensitive.
4. Parse `Uri` → `Invalid("url …: <parse error>")`.
5. For every default header name absent from the request, append all its default values
   (`try_append` overflow → `Invalid("too many request headers")`). Request headers win per name.
6. Body kept only if non-empty and method is not `GET`/`HEAD`.
7. `h3` (not Android): `Http3` → `!alt_svc.h3_penalized(uri)`; `Auto` → `alt_svc.knows_h3(uri)`; `Http1`/`Http2` → false.
8. `decompress` (not Apple/Android) = `options.decompress && !headers.contains(Accept-Encoding)`.
9. `redirects = req.redirects.unwrap_or(client.redirects)`; `timeouts = req.timeouts.or(client.timeouts)` then
   `EffectiveTimeouts` (connect default 60 s); `use_cookies = client.use_cookies && req.cookies == Inherit`.

`send` sequence:
1. `prepare` (errors return before any I/O).
2. `request_uri = uri.clone()` if `altsvc::LEARNS` (Windows/Linux).
3. `h3_attempt = Attempt::start()` (network generation + `Instant::now()`) if `LEARNS && prepared.h3`.
4. `(tx, body) = BodyStream::pair_for(&method)` (HEAD → no body expected).
5. If `total` set: `body.set_deadline(now + total)` (before the backend starts).
6. `backend.start(prepared, tx)?` — `Err` means nothing started.
7. `head = poll_fn(|cx| body.poll_head(cx)).await?`.
8. Alt-Svc learning (LEARNS only): `answered = body.take_url()` (`Some` only if the backend
   followed redirects). If there was an h3 attempt, no redirect (`answered == None`) and the head
   reported a version: `HTTP_3` → `h3_worked(uri, attempt)`; otherwise if the connection was
   dialed (Linux: `Connection::Dialed`; other OSes always) → `h3_failed(uri, attempt)`.
   Then `alt_svc.observe(answered.unwrap_or(uri), &head.headers)`.
9. Return `Response { status, headers, body }`.

`connect_ws`: `prepare(Kind::WebSocket)`, then `rt::timeout(total, backend.connect_ws(prepared))`;
elapsed → `Timeout { Total }`. `total` bounds only the handshake. Android → `Unsupported`.

### 1.2 `ClientOptions` (builder; setters take `self`, return `Self`, `#[must_use]`; nothing is readable back)

| Option (setter) | Type | Default | Meaning |
|---|---|---|---|
| `base_url` | `impl Into<String>` | none | prefix for scheme-less request URLs (see join rule) |
| `user_agent` | `impl Into<String>` | `net/<version>` | request header overrides |
| `default_header(name, value)` | strings, repeatable | none | added unless request sets same name; validated at `build` |
| `proxy` | `ProxyOptions` | `System` | see §3.4 |
| `use_cookies` | bool | true | OS jar: `NSHTTPCookieStorage`, WinHTTP session cookies, curl in-memory share, `java.net.CookieManager` |
| `redirects` | `Redirects` | `{max:10}` | per-request overridable |
| `timeouts` | `Timeouts` | all `None` | per-field overridable |
| `timeout` / `connect_timeout` / `idle_timeout` | `Duration` | — | set one field each |
| `decompress` | bool | true | ask compressed, decode natively; decoded responses lose `Content-Encoding`/`Content-Length` |
| `http_version` | `HttpVersionPref` | `Auto` | §3.6 |
| `alt_svc_dir` | `impl Into<PathBuf>` | none (memory only) | §4 |
| `max_connections_per_host` | `NonZeroUsize` (stored `Some`) | OS default | |
| `max_ws_message` | u64 | 16 MiB | larger incoming message → `BodyLimit`, close 1009 |
| `network_qos` | `qos::Qos` | `Default` | §3.7 |
| `allows_expensive` | bool | true | metered / cellular / roaming |
| `constrained_networks` | `ConstrainedNetworks` | `Auto` | data saver / low data mode |
| `accept_invalid_certs` | bool | false | only exists under `cfg(test)` or `cfg(net_test_tls)`; constant `false` in shipping builds so skip paths compile out |
| `build()` | → `Result<Client, NetError>` | | |

Setters are macro-generated (`setters!`); OS-only setters come from a sealed trait
`ClientOptionsExt` (implemented only for `ClientOptions`) via `os_setters!`, so the
inherent API is identical on every target.

Per-OS extension traits:

| Module | Trait setters | Default |
|---|---|---|
| `net::apple::ClientOptionsExt` | `waits_for_connectivity(bool)` (`waitsForConnectivity`), `allows_cellular(bool)` (`allowsCellularAccess`), `url_cache(bool)` (shared `NSURLCache`; off = ephemeral session), iOS only `multipath_handover(bool)` | false, true, false, false |
| `net::windows::ClientOptionsExt` | `autologon(Autologon)` → `WINHTTP_OPTION_AUTOLOGON_POLICY` (`Intranet` default, `Never`, `Always`) | `Intranet` |
| `net::android::ClientOptionsExt` | `traffic_stats_tag(i32)` (stored `Some`) | none |
| `net::android` also | `register_runtime` (unsafe: raw `JavaVM*` + `Context`), `clear_runtime` | |

Enums (all `#[non_exhaustive]`, `Copy`, `Default`):
- `HttpVersionPref { Auto (default), Http1, Http2, Http3 }`.
- `ConstrainedNetworks { Auto (default: deny only for Qos::Background), Allow, Deny }`.
- `CookiePolicy { Inherit (default), Skip }` — per request; can opt out, never back in.

Internal `NetworkAccess { expensive, constrained }` (true = may use): `expensive = allows_expensive`;
`constrained = Auto ⇒ qos != Background, Allow ⇒ true, Deny ⇒ false`. `all()` = both true (skip the OS query).
`deny(cost)`: constrained first (`"network is constrained: data saver / near its data limit (constrained_networks)"`),
then expensive (`"network is expensive: metered / roaming (allows_expensive = false)"`). Denial → `NetError::Connect`.

### 1.3 `RequestOptions`

`RequestOptions::new()`; setters `redirects(Redirects)` (stored `Some`), `timeouts(Timeouts)`,
`cookies(CookiePolicy)`, `timeout(Duration)` (total only). `Default`, `Clone`, `PartialEq`.

### 1.4 `Request` (plain data; `Clone`; fields public)

`{ method: Method, url: String, headers: HeaderMap, body: Option<Bytes>, options: RequestOptions }`.

| Method | Behaviour |
|---|---|
| `get(url)`, `post(url)`, `new(method, url)` | no headers/body |
| `header(name, value) -> Result<Self>` | `insert` (replace). `HeaderName: TryFrom<K>`, `HeaderValue: TryFrom<V>`. Errors `Invalid("header name")`, `Invalid("header value for \"x\"")`. Credential names get `set_sensitive(true)` |
| `body(impl Into<Bytes>)` | raw; no Content-Type |
| `text(impl Into<Text>)` | sets `Content-Type: text/plain; charset=utf-8` |
| `encoded(&T, codec) -> Result<Self>` | codec content type validated first (`Invalid("content type …")`), then `codec.encode` (its error), then sets body + Content-Type |
| `options(RequestOptions)` | replace overrides |

`Debug` redaction: URL userinfo → `scheme://<redacted>@host…` (only `@` inside the authority, i.e.
before first `/ ? #` after `://`); header values that are credentials → `<redacted>`; body shown as its length.

Credential headers (`policy::CREDENTIAL_HEADERS`): `authorization`, `cookie`, `proxy-authorization`,
`x-api-key`, `api-key`, `x-goog-api-key`. `is_credential(name, value) = value.is_sensitive() || name ∈ list`.
Credentials: hidden in Debug, stripped on cross-origin redirect, never HPACK/QPACK-indexed.

### 1.5 `Response`

`{ pub status: StatusCode, pub headers: HeaderMap, pub body: BodyStream }` (final hop).

| Method | Behaviour |
|---|---|
| `version() -> Option<Version>` | from head; Apple: `None` until task metrics arrive at body end (`set_version`) |
| `bytes()` | collect all |
| `bytes_limited(max: u64)` | cumulative length `> max` → `BodyLimit(max)` (checked per chunk, before copying) |
| `text()` | `Text::try_from(bytes)` → `Protocol("utf-8 body: …")` |
| `decode(codec)` | `codec.decode(bytes)` |
| `events() -> SseStream` | `body.frames(SseDecoder::default())` |

Collect algorithm (`collect(max)`):
- `hint = expected_len(status, headers)` capped by `max`, else 0.
- A body that is exactly one non-empty chunk is returned as that `Bytes` (zero copy). Empty chunks skipped.
- On the second chunk, accumulate into a `Vec`, growing with `reserve_target(need, hint)`:
  `if hint >= need { min(hint, max(2*need, 1 MiB)) } else { 2*need }` (a lying Content-Length commits at most
  max(2×arrived, 1 MiB) ahead). `try_reserve_exact` failure → `Io("no memory for a N-byte body")`.
- At the end, `shrink_to_fit` if spare capacity > len/8.

### 1.6 `BodyStream`

`Stream<Item = Result<Bytes, NetError>>`. `async next_chunk()`, `BodyStream::empty()` (already
closed), `frames(decoder) -> Frames<D>`. Dropping it before the end cancels the transfer. After the
terminal item it returns `None` forever (an `Err` is followed by `None`; no `Ok` after `Err`).
Internals in §2.

### 1.7 Framing: `FrameDecoder`, `Frames`, `LineDecoder`

```rust
pub trait FrameDecoder {
    type Frame;
    fn feed(&mut self, chunk: Bytes);                       // unscanned rest of previous chunk stays in front
    fn next_frame(&mut self) -> Result<Option<Self::Frame>, NetError>; // None = feed more
    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError>;     // EOF; at most once, never after an error
}
```

`Frames<D>` (`Stream<Item = Result<D::Frame>>`, `Unpin`, `decoder()` accessor). `poll_next`:
1. If `done` → `Ready(None)` (fused).
2. Loop: `next_frame()`: `Some` → yield; `Err` → `end(e)` (sets done, **cancels the body now**), yield `Err`.
3. If bytes fed during this poll ≥ `POLL_BUDGET` (= `HIGH_WATER` = 256 KiB) → `wake_by_ref`, `Pending`
   (a frameless stream cannot monopolize the executor thread).
4. Poll body: chunk → `fed += len; feed(chunk)`; body `Err` → `end(e)`; `None` → done, yield `finish().transpose()`; `Pending` → `Pending`.

`LineDecoder` (JSON Lines / NDJSON): frame ends at LF; one CR immediately before LF is dropped
(also when the CR ended the previous chunk); empty lines are frames; an unterminated last line is a
frame at `finish` (its trailing CR also dropped). Default max `DEFAULT_MAX_LINE_BYTES = 1 MiB`;
CR not counted in the length. Error `Protocol("line over N bytes")`. Cap checked before copying:
unterminated input fails once `carry + chunk > max + 1` (the +1 allows a CR that a later LF strips).
Line inside a chunk = zero-copy slice; split line copied once into `carry`. Feeding before draining
concatenates the unscanned rest with the new chunk.

### 1.8 Codecs and `Text`

```rust
pub trait Encode<T: ?Sized> { fn content_type(&self) -> Option<&'static str>; fn encode(&self, v: &T) -> Result<Bytes, NetError>; }
pub trait Decode<T>         { fn decode(&self, bytes: Bytes) -> Result<T, NetError>; }
```
Blanket impls for `&C`. The crate has no serialization dependency; consumers implement e.g.
`impl<T: Serialize> Encode<T> for AppJson` (see `tests/fixtures_matrix.rs`).

`Text`: validated UTF-8 owning `Bytes` (invariant: always valid UTF-8). `from_static`, `as_str`,
`as_bytes`, `TryFrom<Bytes>` (validates, no copy; error `Protocol("utf-8 body: …")`), `From<&str|String|Cow<str>>`,
`Into<Bytes>`, `Into<String>` (reuses buffer if unique), `Deref<Target=str>`, `Borrow<str>`, `AsRef<str|[u8]>`,
`Display`. `Hash` hashes as `str` (required for `Borrow<str>` map lookups). `Debug` prints as a string.
Internal `Text::lossy(src, part)`: zero-copy slice if valid, else lossy-decoded copy.

### 1.9 SSE types

`SseDecoder` (`Default` = 1 MiB limit; `with_max_event_bytes(max)` clamps to `1..=u32::MAX/8` ≈ 512 MiB),
`feed(Bytes)`, `next_event() -> Result<Option<SseEvent>>`, `last_event_id() -> &str` (`""` if none),
`retry() -> Option<u64>`. Implements `FrameDecoder` (`finish` discards an unterminated event, returns `None`).
`SseStream = Frames<SseDecoder>`; `stream.decoder().last_event_id()` for reconnects.
`parse_sse_bytes(Bytes) -> Result<Vec<SseEvent>>` (whole buffer, default limit; unterminated tail discarded).
`DEFAULT_MAX_EVENT_BYTES = 1 MiB`.

`SseEvent` (`Clone`, `PartialEq` on data/id/event/retry, `AsRef<[u8]>` = data):
`data() -> &[u8]` (lines joined by `\n`), `into_data() -> Bytes`, `data_str() -> Result<&str>` (`Protocol`),
`id() -> Option<&str>`, `event() -> Option<&str>` (`None` = default), `event_type() -> &str` (`"message"` default),
`retry() -> Option<u64>`. Rules in §5.

### 1.10 WebSocket types

See §6. `WsMessage { Text(Bytes), Binary(Bytes), Ping(Bytes), Pong(Bytes), Close(Option<(u16, String)>) }`
(`#[non_exhaustive]`), `WsConnection { send, recv, close }`.

### 1.11 Errors

```rust
#[non_exhaustive] pub enum TimeoutPhase { Connect, Idle, Total }
#[non_exhaustive] pub enum NetError {             // Debug, Clone, PartialEq, Eq, Error
    Timeout { phase: TimeoutPhase }, Dns(String), Connect(String), Tls(String),
    TooManyRedirects, BodyLimit(u64), Cancelled, Invalid(String),
    Unsupported(&'static str), Protocol(String), Io(IoError),
    Backend { domain: &'static str, code: i64, message: String },
}
pub struct IoError { kind: io::ErrorKind, raw_os_error: Option<i32>, message: Cow<'static, str> } // kind(), raw_os_error(), message()
```

| Variant | Display | Produced when (core-visible sources) |
|---|---|---|
| `Timeout{Connect}` | `connect timeout` | native connect deadline (DNS+TCP/QUIC+TLS; WinHTTP: until request head written); WS upgrade stall bounded by connect |
| `Timeout{Idle}` | `idle timeout` | native no-progress deadline; also any `io::Error` of kind `TimedOut` converted via `From` |
| `Timeout{Total}` | `total timeout` | core deadline timer on an exchange; `connect_ws` handshake over `total`; WS `close()` handshake over 10 s |
| `Dns(msg)` | `dns error: …` | backend resolution failure |
| `Connect(msg)` | `connect error: …` | refused/no route/reset before response; denied by `allows_expensive`/`constrained_networks` |
| `Tls(msg)` | `tls error: …` | handshake / certificate failure |
| `TooManyRedirects` | `too many redirects` | `hops >= max` on a followable 3xx (`max > 0`) |
| `BodyLimit(n)` | `response body exceeded n bytes` | `bytes_limited`; incoming WS message > `max_ws_message` |
| `Cancelled` | `request cancelled` | dropped oneshot sender (`util::oneshot`); `poll_head` after the head was taken |
| `Invalid(msg)` | `invalid request: …` | bad URL/scheme/base URL/header/default header/content type; unsendable WS close code/reason; non-UTF-8 text frame on send; too many headers |
| `Unsupported(what)` | `unsupported: …` | feature absent on this OS/stack (Android WS, `https://` proxy on Apple/WinHTTP/Android, Apple `Http1`, ping/pong send on WinHTTP/Apple, no libcurl, old curl WS, no Context on Android, cookie-off with app CookieHandler on Android fallback) |
| `Protocol(msg)` | `protocol error: …` | invalid status (`invalid status N`), head > 1024 fields, Content-Length mismatch on close, `transfer ended before the response head`, SSE line/event over limit, line over limit, UTF-8 failures, WS close code/reason/payload invalid, `websocket is closed`, expected data frame |
| `Io(IoError)` | `io error: msg (os error N)` | OS errno/Win32 (`NetError::os(code, ctx)`); `NetError::io(msg)` with kind `Other` (e.g. `transfer ended without completing the response`, `curl reactor stopped`, OOM collecting a body) |
| `Backend{domain,code,message}` | `message (domain code)` | native non-OS codes: `"curl"` CURLcode, `NSURLErrorDomain`, Android `NetworkException` |

Conversions: `From<io::Error>`: `TimedOut` → `Timeout{Idle}`; else `Io` with kind, raw code, `to_string()`.
`From<NetError> for io::Error`: `Timeout→TimedOut`, `Cancelled→Interrupted`, `Invalid→InvalidInput`,
`Unsupported→Unsupported`, `Protocol|BodyLimit→InvalidData`, `Connect→ConnectionRefused`,
`Io` with raw code → `from_raw_os_error(code)` (round-trips), `Io` without → its kind, rest → `Other`.
`Backend` never maps to an OS code.

## 2. Backend contract

### 2.1 Interface each platform provides (cfg-selected concrete types, no trait object)

```rust
pub(crate) struct PlatformClient;          // Send + Sync
impl PlatformClient {
    fn new(options: Arc<ClientOptions>) -> Result<Self, NetError>;        // lazy: no thread/session yet
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError>; // hand off and return; Err = nothing started
    async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError>;
}
pub(crate) struct PlatformWebSocket;       // Send + Sync + Debug; closes on Drop
impl PlatformWebSocket {
    async fn send(&self, m: WsMessage) -> Result<(), NetError>;   // never Close (core routes it to close)
    async fn recv(&self) -> Result<WsMessage, NetError>;           // cancel-safe on Linux (inbox)
    async fn close(&self, code: u16, reason: &str) -> Result<(), NetError>; // code/reason pre-validated
}
#[cfg(windows)] fn watch_network();        // register OS change notifications lazily
```

`Prepared` (all policies effective): `method`, `url: String` (absolute, no fragment; `http(s)` for
`start`, `ws(s)` for `connect_ws`), `uri: Uri`, `headers` (merged with defaults incl. UA),
`body: Option<Bytes>` (non-empty, method carries one), `redirects`, `timeouts: EffectiveTimeouts { total: Option, connect: Duration (default 60 s), idle: Option }`,
`use_cookies`, `decompress` (not Apple/Android), `h3` (not Android).

### 2.2 `ChunkSender` (producer, held by the backend; cheap `Clone`, counted)

| Call | Contract |
|---|---|
| `set_control(Arc<dyn BodyControl>)` | once, before data. If the consumer already cancelled → `control.cancel()` immediately. If closed → ignored. If already paused → `set_paused(true)` delivered now |
| `respond_with(Head, HeadInfo)` | once (later calls ignored). `HeadInfo { url: Option<Uri> (effective URL after native redirects), decoded: bool, connection: Connection (Linux: Dialed/Pooled) }`. `decoded=true` → strip `Content-Encoding` and, only if it was present, `Content-Length`. Records `expected = expected_len(...)` unless HEAD request. Wakes consumer |
| `push(Chunk) -> Pushed` | `Chunk::Owned(Bytes)` or `Chunk::Borrowed(&[u8])`. Returns `Queued`, `Paused` (window full: pull-style backends take no more until resumed), `Closed` (terminal: abort transfer). Wakes consumer if non-empty |
| `push_quiet` + `wake()` | Winsock: batch without per-frame wakes, one wake per receive batch |
| `fail(NetError)` | terminal; delivered after queued chunks; fails head if still pending |
| `close()` | clean end; if a `Content-Length` was expected and `received != expected` → `Protocol("response body ended after X of Y bytes (Content-Length)")` instead |
| `close_withheld()` | Android: clean empty end ignoring Content-Length (3xx whose body HttpEngine cannot read) |
| `set_version(Version)` | Apple: protocol learned after the head |
| `room()` | WinHTTP: `high_water - buffered` (read sizing via `read_len(arrived, room)` = min, never 0) |
| `is_closed()`, `is_paused()`, `head_pending()` | polled by curl/Android callbacks |
| `Drop` of the last clone without terminal call | `fail(Io("transfer ended without completing the response"))` — consumer never hangs |

`Head { status: StatusCode, headers: HeaderMap, version: Option<Version> }`; `Head::new(u16, …)` validates via
`policy::status` (`http::StatusCode::from_u16`: only 100..=999 valid, else `Protocol("invalid status N")`).

`expected_len(status, headers)`: `None` if `bodyless(status)` (1xx, 204, 304) or `Transfer-Encoding` present;
otherwise every `Content-Length` value, split on `,`, trimmed, parsed with `parse_u64` (ASCII digits only,
u64 range incl. `u64::MAX`); all must agree numerically (`5` and `05` agree) else `None`; none → `None`.

### 2.3 `BodyControl` (backend hooks the core calls)

```rust
pub(crate) trait BodyControl: Send + Sync + 'static {
    fn set_paused(&self, paused: bool);  // level-triggered flow control
    fn cancel(&self);                     // at most once; consumer gone or total deadline
}
```
- May be called on any thread (backend callback thread for pause-from-push; consumer executor for
  resume-from-poll and cancel-from-drop). Must only signal (atomics, post a command, thread-safe OS call),
  never block. No core lock is held while it runs, so re-entering the `ChunkSender` is allowed.
- `apply_flow` loop: call `set_paused(level)`, re-lock, if closed or state level unchanged → done, else call
  again with the new level. The last call always carries the current level.
- The core drops the control at the terminal transition (breaks `ctx → sender → control → ctx` cycles).

### 2.4 Exchange state (`Shared`, one `Arc` per exchange)

```
State { head: Pending|Ready(Result<Head>)|Taken, ready: VecDeque<Result<Bytes>>, tip: BytesMut,
        buffered: usize, paused, closed, cancelled, control: Option<Arc<dyn BodyControl>>,
        url: Option<Uri>, timer: Option<rt::Sleep>, connection (linux), expected: Option<u64>,
        received: u64, version: Option<Version> }
Shared { state: Mutex<State>, waker: AtomicWaker, high_water: usize, head_request: bool, senders: AtomicUsize }
```

Constants: `HIGH_WATER = 256 KiB`, low water = `high_water / 4` (64 KiB), `COALESCE_MAX = 16 KiB`.

Queueing (`append`): chunk ≥ 16 KiB → flush tip, enqueue as own item (owned: zero-copy; borrowed: one copy).
Smaller → if `tip + len > 16 KiB` flush tip; append to tip. `pop`: front of `ready`, else freeze tip.
`queue`: if closed → `Closed`; add len to `buffered` and `received`; `full = buffered >= high_water`;
first time full → `paused = true`, `set_paused(true)`. Returns `Paused` whenever full (level, not edge).
`poll_next`: pop; on `Ok(b)`, `buffered -= len`; if `paused && buffered <= low` → `paused = false`,
`set_paused(false)`. Nothing queued: closed → `None`, else register waker under the lock → `Pending`.

Terminal transition (`terminate(err)`, idempotent): `closed = true`; flush tip; if head pending → head =
`Err(err.clone())` or `Protocol("transfer ended before the response head")`; push `Err(err)` if any;
take control and timer (released outside the lock).

Cancellation (`BodyStream::cancel`, called by `Drop` and by `Frames` on error): `cancelled = true`;
free `ready`/`tip`, `buffered = 0`; `terminate(None)`; if a control was taken → `control.cancel()`.
Because `terminate` is a no-op once closed, dropping after a clean close never cancels. Dropping the
`send` future before the head drops the `BodyStream` → cancel.

Total deadline (`set_deadline(at)`): `rt::sleep_until(at)` polled once with a waker built from the `Arc<Shared>`
itself (implements `Wake`), stored under the lock; already elapsed → expire now. On wake, `expire()`:
if closed → nothing; re-poll the timer (spurious early wake re-registers); else `cancelled = true`,
`terminate(Some(Timeout{Total}))`, wake consumer, `control.cancel()`. Fires with nobody polling. Queued
bytes are still delivered, then the timeout. A body completed before the deadline is delivered in full.
Every terminal transition drops the timer, so a finished-but-unread response holds no timer entry.

Backpressure overshoot is backend-specific: WinHTTP sizes reads to `room()` (one read in flight);
curl accepts the callback that fills the window and pauses the next (lazy `CURLPAUSE`, resumed via
`Cmd::Flow`); Apple (`suspend`) and Android hear the level asynchronously so in-flight data still arrives;
the Winsock inflate queue was the known unbounded case (DECISIONS §6 says since fixed: the decoder stops
at high water and holds compressed input until resume).

### 2.5 Backend threading models (skim)

| Backend | Threads | Body flow | Cancel |
|---|---|---|---|
| Linux curl | one reactor thread per client (512 KiB stack, QoS set from `network_qos`) owning multi + easies + upgraded WS fds; other threads `post(Cmd)` over mpsc + `curl_multi_wakeup`; `curl_multi_poll` sleeps. Reactor outlives the last `Client` (`Cmd::Shutdown`) until live bodies/sockets end | `write_cb` pushes (`Borrowed`); intake flag pauses lazily | `Cmd::Cancel(id)` |
| WinHTTP | no own thread; WinHTTP callbacks wake `rt` tasks | reads sized by `room()` (64 KiB declared, TLS 32 KiB; `WinHttpQueryDataAvailable` for undeclared so SSE flushes deliver at once) | handle close |
| Winsock | all on `rt` reactor; own pool per origin | `push_quiet` per frame + one `wake` | task drop |
| Apple | serial delegate `NSOperationQueue`; session invalidated when last `Client` drops (live bodies finish first) | delegate pushes; `suspend`/`resume` | task cancel |
| Android | process-wide worker pool, engines shared by engine-level config | JNI callbacks | `UrlRequest.cancel` |

Redirects: curl and Winsock follow in the core (`policy::next_hop`, a new easy/request per hop, proxy route
decided per hop), Apple/Android per-hop delegate + `policy::redirect`, WinHTTP native + policy.
Backends report the effective URL via `HeadInfo::url` when they followed redirects natively.

## 3. Policies

### 3.1 Timeouts

`Timeouts { total, connect, idle: Option<Duration> }` (`Copy`, `Default` all `None`). `or(fallback)` per field.

| Field | Semantics | `None` |
|---|---|---|
| `total` | whole exchange, `send` until body end (or WS handshake). Enforced by the core on every OS with an `rt` timer (§2.4), identical everywhere | no limit |
| `connect` | DNS + TCP/QUIC + TLS (native approximation) | 60 s (`DEFAULT_CONNECT`, WinHTTP's default, applied once in the core; curl's own 300 s is not used). Apple has no connect phase |
| `idle` | no progress for this long (native approximation) | no limit |

Per-OS mapping (from `platform/mod.rs`):

| Policy | Apple | WinHTTP | curl | Android |
|---|---|---|---|---|
| `timeouts.total` | core `rt` timer (fires unpolled, cancels) | core | core | core |
| `timeouts.connect` | — (no knob) | `rt` timer until request head written (resolve, proxy, TCP, TLS, free connection) | `CONNECTTIMEOUT_MS` | `setConnectTimeout` (fallback only) |
| `timeouts.idle` | `timeoutInterval` | `rt` timer per receive wait (WinHTTP's own tick at 4 s); also send timeout for the handshake | `LOW_SPEED_*` (< 1 B/s over the period) | `setReadTimeout` (fallback only) |

WinHTTP also counts TLS handshake (inside connect), the whole upload and the whole response head
against `idle`, and reports a send timeout on an established connection as `Idle`. ms conversions:
`millis(d, max) = clamp(d.as_millis(), 1, max)`.

### 3.2 Redirects

`Redirects { pub max: u8 }`, default `{ max: 10 }`, `Redirects::NONE = { max: 0 }`, `follows() = max > 0`.

`redirect(policy, hops, status, method, from, to) -> Redirect`:
1. Not `301|302|303|307|308`, or `max == 0` → `Stop` (3xx returned to caller).
2. `hops >= max` → `TooMany` (→ `NetError::TooManyRedirects`).
3. To GET: `301|302` and method is `POST`; `303` and method not `GET`/`HEAD`; `307|308` never.
   `Follow { method: GET or same, drop_body: to_get, strip_credentials: Origin(from) != Origin(to) }`.

`Origin`: scheme `https|wss` ⇒ secure (ws folds onto http), host without IPv6 brackets compared
case-insensitively, port explicit (default 443/80). `None` without scheme or host (≠ any origin).

`next_hop(req, hops, status, location)`: `Location` (must be text) resolved by `target(base, loc)`;
unusable → deliver response. `Hop::apply`: if `drop_body` remove body and `BODY_HEADERS`
(`content-type`, `content-length`, `content-encoding`, `content-language`, `content-location`); if
`strip_credentials` remove every `CREDENTIAL_HEADERS` name and every name with any sensitive value;
set method, url, uri; `hops += 1`. `follow()` = next_hop + apply.

`target(base, location)`: `resolve_reference(base, location.trim())`; scheme must fit: HTTP base accepts
`http|https`; WS base accepts `ws|wss` and maps `http→ws`, `https→wss`; anything else → `None`.

`resolve_reference` = strict RFC 3986 §5.2.2 with fragment dropped: `g:h`/`http:g`/`https:/x` (scheme
without authority) → `None`; network-path `//g` keeps base scheme; empty path keeps base path as written
and base query unless one given; relative merge uses base dir; `remove_dot_segments` per §5.2.4 (also
applied to absolute references: `http://x/a/../b` → `http://x/b`). The test table covers all RFC 3986
§5.4.1/§5.4.2 examples.

### 3.3 Decompression

`decompress` (default on) asks for compressed content and decodes natively; only when the caller set
no `Accept-Encoding`. Backends report `HeadInfo::decoded`; the core then strips `Content-Encoding` and
(if that was present) `Content-Length` (`strip_decoded`), so headers describe delivered bytes, and the
Content-Length check (§2.2) applies only to undecoded bodies.

| Apple | WinHTTP | curl | Android |
|---|---|---|---|
| always on (`decoded: true`) | `DECOMPRESSION` flags; WinHTTP normalizes headers itself (`decoded: false`) | `ACCEPT_ENCODING ""` (`decoded` = a coding this build handles) | `HttpEngine` always decodes (`true`); `HttpURLConnection` strips its own headers (`false`) |

### 3.4 Proxy

`ProxyOptions { System (default: WPAD/PAC/settings/env as the OS defines), None, Custom(CustomProxy) }`.
`ProxyOptions::custom(http: Option<&str>, https: Option<&str>, bypass: Option<&str>)`: neither → `Invalid("custom proxy needs http or https")`.
Bypass list split on `, ; space \t \n`, lowercased, `.domain` rewritten to `*.domain`.

`CustomProxy { http, https: Option<ProxyUrl>, bypass: Vec<Box<str>> }`:
- `for_target(uri)`: `https|wss` → `https.or(http)`; else `http`.
- `bypasses(host)`: `*` all; `<local>` = host without `.` or `:`; `*.d` = proper subdomain of `d` only (not `d` itself, not `xd`); else exact.

`ProxyUrl` (private fields; only constructible by parsing): `[http://|https://]host[:port][/]`,
scheme case-insensitive, default `Http`, default port 8080, port 1..=65535; host = `[A-Za-z0-9-._]+`
or `[IPv6]` (must parse as `Ipv6Addr`). Userinfo, path, query, other schemes (`socks5://`) → `Invalid("proxy url: want [http(s)://]host[:port][/]")`
(URL never echoed). `Display` = `host:port` / `[v6]:port`; reparse of `scheme://Display` is identity.
`ProxyScheme { Http (plaintext; HTTPS via CONNECT), Https (TLS to proxy) }`.

| Apple | WinHTTP | curl | Android |
|---|---|---|---|
| dictionary; `https://` proxy → `Unsupported` | named proxy + bypass; `https://` → `Unsupported` | `PROXY`/`NOPROXY`; `https://` → `CURLPROXY_HTTPS` if curl has HTTPS-proxy (≥ 7.52) else `Unsupported` | `java.net.Proxy` on fallback (`None`/`Custom` skip HttpEngine); `https://` → `Unsupported` at `Client` creation |

Proxy auth goes through the OS (Negotiate/NTLM) or a `proxy-authorization` header.

### 3.5 Cookies

`use_cookies` (client) ∧ `CookiePolicy::Inherit` (request) = jar used. Winsock build keeps no cookie store.
Android fallback with an app-installed default `CookieHandler` and cookies off → `Unsupported`.

### 3.6 HTTP version and HTTP/3

| Pref | Meaning |
|---|---|
| `Auto` | ALPN h2 when offered; h3 only for origins known via Alt-Svc (Apple/Android: OS store; Windows/Linux: core cache) and not penalized |
| `Http1` | 1.1 only (Apple: `Unsupported`, no public h2 switch) |
| `Http2` | h2 via ALPN, fallback 1.1 |
| `Http3` | treat every origin as advertising h3, fallback TCP; still skipped while the origin serves a penalty on this network |

| h3 mapping | Apple | WinHTTP | curl | Android |
|---|---|---|---|---|
| attempt | `assumesHTTP3Capable`; else native discovery | `HTTP3` protocol flag (Winsock: own QUIC per origin) | `CURL_HTTP_VERSION_3` (h3 raced with TCP; curl ≥ 7.88; https only) | none per request (`Http3` = QUIC on) |
| failed h3 evidence | CFNetwork's own | any non-h3 version (QUIC dialed per request) | non-h3 on a *new* connection (`Connection::Dialed`) | HttpEngine's own |
| version report | task metrics `networkProtocolName` after body | head | `CURLINFO_HTTP_VERSION` | `getNegotiatedProtocol` / status line |

Windows: QUIC handshake budget ≤ 2 s before TCP fallback. `alpn_version`: `http/1.0`, `http/1.1`, `h2`,
`h3*`/`quic*` → HTTP/3.

`curl_gate::http_version(pref, h3_for, version, features)`: `Http1` → `1_1`; else h3 if `h3_for` is https and
curl ≥ 7.88 and feature bit `HTTP3` → `3`; else `HTTP2` feature → `2TLS`; else `NONE`. curl version gates
(`since`): FLOOR 7.68 (`multi_poll` 7.66 + `multi_wakeup`), PREREQ 7.80, WEBSOCKET 7.86, H3_FALLBACK 7.88,
SHARED_RECV_BUFFER 8.7 (enables 64 KiB `BUFFERSIZE`), EARLY_DATA 8.11. `sends_empty_body`: every method
except GET/HEAD sends `Content-Length: 0`. `not_in_build(code)`: `CURLE_NOT_BUILT_IN (4)` / `CURLE_UNKNOWN_OPTION (48)`.
Libraries without async DNS are skipped.

### 3.7 Network QoS and data cost

`network_qos` default `Qos::Default`: no hint; transfers run at the class of whatever drives them.

| Class | Apple | Windows | Linux | Android |
|---|---|---|---|---|
| `Default` | `NetworkServiceTypeDefault`, queue infers QoS | nothing | reactor thread inherits creator's class | `MEDIUM`, workers inherit |
| `Background` | `NetworkServiceTypeBackground` + queue QoS | LEDBAT hint (`TCP_PRIORITY_HINT` / `SIO_SET_PRIORITY_HINT`) | reactor `Background` | `IDLE` + Background workers |
| `Utility` | queue QoS | nothing | reactor `Utility` | Utility workers |
| `UserInitiated`/`UserInteractive` | `NetworkServiceTypeResponsiveData` + queue QoS | nothing | reactor class | `HIGHEST` + workers |

Windows CPU class is `rt`'s (`rt::Builder::qos`). `Background` also skips constrained networks (Auto).

| OS | Expensive | Constrained | Enforcement |
|---|---|---|---|
| Apple | cellular/hotspot | Low Data Mode | `NSURLSessionConfiguration` (waits under `waits_for_connectivity`) |
| Windows | metered or roaming | near/over data limit | `GetNetworkConnectivityHint` at request start (~1 µs), only while something is denied |
| Android | `isActiveNetworkMetered` | metered ∧ Data Saver | JNI query at start, only while denied; unreadable cost denies; request bound to checked network |
| Linux | — | — | always allowed (no cheap signal) |

### 3.8 Loopback policy tests

`tests/loopback_policy.rs` (Windows + Linux, std-socket servers, `ProxyOptions::None`):
- `credentials_stay_on_their_origin`: 307 to another port on 127.0.0.1 drops `authorization`, `cookie`,
  `x-api-key`, keeps `x-keep`; same-origin redirect keeps `x-api-key`.
- `a_stalled_websocket_upgrade_times_out`: server accepts and never answers; `connect_timeout(1 s)` makes
  `connect_ws` fail with `Timeout{..}` in < 10 s (skip if `Unsupported`).

Other policy constants: `MAX_HEAD_FIELDS = 1024` (names + repeats; `http` panics past 32,768),
`Protocol("response head over 1024 fields")`. Header-line parsing (`append_header_line`): strip LF then CR;
no colon → skip; empty name or whitespace before colon → skip; value trimmed; invalid name/value bytes →
skip silently; obs-text kept. Status line `HTTP/x[.y] NNN[ reason]`: exactly 3 digits followed by end/space/CR/LF.
Windows resend rule (`policy::resend(reused, lost_before_response) = reused && lost`), max 50 resends,
Chromium `ShouldResendRequest`; never after timeout or response bytes or on a fresh connection.

## 4. Alt-Svc cache (`altsvc.rs`) and network generation (`network.rs`)

`LEARNS = cfg!(any(windows, linux))`. Apple/Android: all methods are no-ops (OS stores).
Constants: `DEFAULT_MAX_AGE = 24 h`, `CAPACITY = 64` entries, `FILE = "alt-svc.txt"`, `MAX_FILE = 32 KiB`,
`BROKEN_BASE = 5 min`, `BROKEN_MAX_SHIFT = 9` (max ≈ 42.7 h).

### 4.1 Parsing one `Alt-Svc` field value for origin `host:port`

Result `Advert { Clear, H3(Duration), Unusable, Invalid }`.
1. Trim; `clear` (case-insensitive) → `Clear`.
2. Split on `,` outside quoted strings (`\` escapes inside quotes); per alternative split on `;` likewise.
3. First param must be `proto=authority` (split at first `=`, trimmed). Authority must be `"quoted"` (no
   escapes), bytes in `[A-Za-z0-9-._~%:\[\]]`, split at last `:` into host and a u16 port.
4. Params: `ma=<digits>` (may be quoted); malformed `ma` invalidates the alternative (it is *not* `ma=0`).
5. `proto` must be a non-empty RFC 9110 token. Then the alternative is *valid*.
6. Usable only if `proto == "h3"` exactly (drafts like `h3-29` don't count), port == origin port, and alt host
   empty or equal to origin host (case-insensitive, brackets ignored) → return `H3(ma)` immediately.
7. After all: any valid → `Unusable`, else `Invalid`.

### 4.2 `observe(uri, headers)` (effective URL after redirects)

- No `Alt-Svc` → return (free). Non-`https` origin → ignore.
- Across all `Alt-Svc` field lines: first `H3` wins; otherwise the last non-Invalid verdict; all Invalid → ignore.
- `H3(ma)` with `ma > 0`: expiry = now + ma (overflow → now + 24 h → now); remove from `withdrawn`; replace or
  `insert` an `Entry { origin (lowercased, unbracketed), expiry, observed: true }`; dirty; `any = true`.
- `Clear`, `Unusable`, or `H3(0)`: remove entry if known (else, with no file, return); add to `withdrawn`
  (bounded 64, oldest dropped); dirty.
- `insert` when full evicts min by `(observed, expiry)` → loaded-only entries first, soonest expiry.

### 4.3 Lookups

- `knows_h3(uri)`: fast path `any == false` (AtomicBool, no lock). https only. Penalized on current network →
  false. Found & unexpired → true; expired → remove (dirty), false. If table empty and no load in flight →
  `any = false`. Every lock first `settle()`s a finished background load.
- `h3_penalized(uri)`: any `Broken` with `until > now && network == current() && same origin`.

### 4.4 Broken alternatives (RFC 7838 §2.4)

`Attempt { network: u64, at: Instant }` captured before `start`.
- `h3_failed(uri, attempt)`: (Windows: `watch_network()` registered on first failure.) If
  `current() != attempt.network` → ignore. Drop `Broken` entries of other networks. Existing entry for the
  origin: only if `until <= attempt.at` (the attempt began after the penalty ended) → `strikes += 1`,
  `until = now + 5 min × 2^min(strikes-1, 9)`; otherwise no change (in-flight/late failures add nothing).
  New entry: evict soonest `until` if 64 held; push with strikes 1, `until = now + 5 min`.
- `h3_worked(uri, attempt)`: remove the origin's `Broken` entries measured on `attempt.network`.
- Penalties are memory only (next process may be on another network). A redirected exchange is never counted.

### 4.5 Persistence

- Directory: absolute `alt_svc_dir` as-is; relative under per-user cache: Windows `%LOCALAPPDATA%`, else
  `$XDG_CACHE_HOME` or `$HOME/.cache` (empty env vars ignored); Android `Context.getCacheDir()`. Apple: unused.
- File format, one per line: `https://<host>:<port> <unix-expiry-secs>\n`; IPv6 written `https://[v6]:port`.
- `load`: skip if metadata fails or size > 32 KiB; read as UTF-8 (fail → empty); per line split at first space;
  require `https://` prefix, split host/port at last `:` (u16); expiry `parse_u64`, `secs - wall_now > 0`,
  mapped to `Instant`; duplicates skipped; `insert` bounds to 64; entries `observed: false`. Bad lines skipped.
- Load runs on `rt::spawn_blocking` at client creation; `any` starts true while loading; lookups may miss
  meanwhile. `settle` merges with `fill(h3, withdrawn, on_disk)`: add only origins neither known nor withdrawn,
  only into free slots (live entries never evicted for disk ones).
- Save on `Drop` of the cache (i.e. last `Client` clone) only if dirty, detached on `rt::spawn_blocking`
  (a process exiting immediately may skip it). `save`: process-wide `static WRITING: Mutex<()>`; keep only
  `observed` entries, then `fill` from a fresh `load(file)` minus `withdrawn`; write remaining-lifetime > 0
  entries as `wall_now + left`; `create_dir_all(parent)`; write `<file>.with_extension("<pid>-<seq>.tmp")`
  (`seq` from a static `AtomicU64`); `rename` over the file; on rename error remove tmp. Best effort; errors ignored.
  Across processes the last rename wins.
- Consequence: a client holding a stale loaded copy never resurrects what another client withdrew; two
  clients' advertisements merge.

curl's `CURLOPT_ALTSVC` is deliberately not used: per-easy cache, no `CURLSH` lock, re-parsed per set and
written per `curl_easy_cleanup`.

### 4.6 Network generation (`network.rs`)

`static GENERATION: AtomicU64` (Acquire load in `current()`); `changed()` = `fetch_add(1, AcqRel)`
(Winsock build: under a waiters mutex, then wakes registered `OnChange` tasks once per change).
State measured on an earlier generation is void (penalties, Winsock pooled connections: parked h1 close,
h2 take no new streams, connections stamped with the generation their connect began on).

| OS | Signal (registered lazily, zero idle wakeups) |
|---|---|
| Windows | `NotifyUnicastIpAddressChange` add/delete, or resume from sleep (`PowerRegisterSuspendResumeNotification`); registered by the first penalty or Winsock connection |
| Linux | `local_address(ip)` per new curl connection: FNV-1a64 (`|1`) of the local IP per family (v4/v6), swapped into a static; differs from a previous non-zero → `changed()`. Loopback (`127.*`, `::1`) and empty ignored. Split-tunnel hosts read as flapping (penalties end early; harmless) |
| Apple / Android | none (OS owns penalties and pools) |

`OnChange` (Winsock): `register(cx)` before reading `current()`; skip if same generation and same waker;
`Drop` leaves the list. `Waiters`/`Slot` (util): inline first waker + Vec; `join/leave` per-future slots with
an epoch so a stale slot never removes another future's entry; `take()` bumps the epoch.

## 5. SSE parser and line decoder (exact rules)

### 5.1 SSE (WHATWG "event stream")

Line splitting (`Lines { skip_lf }`): line ends at LF, CRLF, or lone CR; mixed allowed. A CR that ends a
chunk sets `skip_lf`; if the next non-empty chunk starts with LF, that LF is consumed as part of the same
ending. `find_eol`: first CR or LF (SWAR over the first 64 bytes, then `memchr2`; Kani build uses a plain scan).

BOM: exactly one leading UTF-8 BOM (`EF BB BF`) at stream start is stripped. If the first bytes are a
proper prefix of the BOM, they are buffered until decidable (split BOM handled). A BOM later in the stream
is ordinary bytes (e.g. `\xEF\xBB\xBFdata: b` is an unknown field → ignored).

Per non-blank line:
- First `:` at index 0 → comment, ignored.
- Field = bytes before first `:`; value = bytes after, minus exactly one leading space. No `:` → whole line is
  the field name, value empty.
- `data`: `data_len += value.len() + 1`; if `data_len > max` → `Protocol("sse event exceeds N bytes")`. Append
  value + `\n` to the data buffer (first line kept zero-copy until a second arrives).
- `event`: empty value → `None` (default type, same as absent); else text (lossy UTF-8 decode if invalid).
- `id`: value containing NUL → ignored entirely (buffer unchanged). Otherwise `last_id = None if empty else value`
  (lossy UTF-8), `id_changed = true`.
- `retry`: only if non-empty and all ASCII digits → `u64` (overflow saturates to `u64::MAX`); sets both
  `retry` (decoder-level, persistent) and `pending_retry` (attached to the next dispatched event). Otherwise ignored.
- Any other field: ignored.

Blank line (dispatch):
1. If `id_changed` → `committed_id = last_id` (the reconnect cursor moves only at a blank line).
2. `event` is taken (reset) and `data_len = 0` **regardless** of data.
3. Data buffer empty → no event (an `event:` from a data-less block never leaks; `pending_retry` survives
   to the next dispatched event).
4. Else emit `SseEvent { data (trailing \n removed), id: last_id (persists across events), event, retry: pending_retry.take() }`.

End of stream (`finish`/`reset_pending`): discard pending data/event/partial line; if `id_changed`, revert
`last_id` to `committed_id`. `last_event_id()` = `committed_id` (outlives the stream).

Limits: a line inside one chunk with `len > max` → `Protocol("sse line exceeds N bytes")`; a carried partial
line checked on every extension (`line.len() + tail.len() > max`), so an unterminated huge line is rejected
before buffering. Max clamped to `[1, u32::MAX/8]`.

Memory/representation (not semantic, but measured): events ≤ 48 bytes total stored inline (`[u8;48]` +
`(start,len)` per field); else a `Shared { buf: Bytes, slots: [u32 span; 3] }` pointing into the chunk
(zero-copy when data is one line and id/event are in the same chunk), else one owned buffer
`data|id|event`. `into_data()` slices the shared buffer only if data ≥ half of it, else copies (a kept
payload never pins a big chunk). Pull-based: one event per `next_event()` call, no per-event queue.
`feed` before draining prepends the unscanned remainder.

Key expected outputs (from tests): `data: x` + any of `\n\n`, `\r\n\r\n`, `\r\r`, `\r\n\n`, `\n\r`, `\r\n\r` → one
event `x`; `data: a\rdata: b\r\ndata: c\n\r\n` → `a\nb\nc`; `: comment\ndata\ndata:x\ndata:  y\nfoo: bar\n\n`
→ `\nx\n y`; `id: 1…`/`data: b`/`id` (empty)/`id: x\0y` → ids `[1, 1, None, None]`; `event: caf\xe9` → `caf\u{FFFD}`,
data bytes kept verbatim (non-UTF-8 allowed); `retry: 1500\n\nretry: 12a\ndata: a\n\nretry: 3000\ndata: b\n\n`
→ retries `[1500, 3000]`.

### 5.2 Lines: see §1.7.

## 6. WebSocket API semantics

`WsMessage` helpers: `payload()` (None for Close), `text(impl Into<Text>)`, `binary(impl Into<Bytes>)`,
`decode(codec)`/`into_text()` (data frames only; else `Protocol("expected a websocket data frame, got …")`;
`into_text` validates UTF-8 without copy).

`WsConnection` (dropping it closes the socket):
- `send(msg)`: `Close(c)` → `close(code, reason)` with `None` = `(1000, "")`; `Text` with invalid UTF-8 →
  `Invalid("websocket text frame is not UTF-8")`; else backend `send`. Resolves when the OS stack accepted the
  frame (WinHTTP: one write in flight, next send waits). Later transport failure surfaces on a later `send`/`recv`.
- `recv()`: next message; after a `Close` further calls fail (`Protocol("websocket is closed")`).
- `close(code, reason)`: validated by `check_close`: code ∈ `1000..=1003 | 1007..=1014 | 3000..=4999`
  (1004/1005/1006/1015 and <1000, 1016–2999, ≥5000 rejected) and reason ≤ 123 bytes → else `Invalid`.
  Backend sends close then waits for the peer's close within `CLOSE_TIMEOUT = 10 s` (Windows/Linux) → else
  `Timeout{Total}`. Messages arriving during close are dropped; ones received before stay for `recv`.

Received-frame validation (shared, all backends that parse frames): `parse_close(payload)`: empty → `None`;
1 byte → `Protocol("websocket close payload of one byte")`; else `close_status(code, reason)`: same code set
as sending, reason ≤ 123 bytes, UTF-8 → else `Protocol`. `received(msg)`: `Text` must be UTF-8
(`Protocol`, RFC 6455 §8.1). Incoming data message over `max_ws_message` → close 1009 (`CLOSE_TOO_BIG`) and
`BodyLimit(max)`; checked before the buffer grows past it. Linux echoes the peer's close code.

Ping/pong: the OS answers pings itself; received pings/pongs are not surfaced on Linux (only Close and data
become messages). Sending `Ping`/`Pong`: Linux curl sends them (`CURLWS_PING`/`PONG`); WinHTTP and Apple →
`Unsupported`. Android: no WebSocket at all (`Unsupported`). Linux requires curl ≥ 7.86 built with `ws`.

Linux receive model: per-socket `Inbox` (ready queue, end error, peer_closed, closing, asked flag, waiters).
The reactor reads only while someone waits and nothing is ready (`WsOp::Want`, once per wait); a message
read for a dropped `recv` future stays queued (cancel-safe). Drop → `Cmd::WsDrop`.

## 7. `reactor.rs` and the `rt` runtime

`reactor.rs` is not an I/O reactor: it is the response bridge (§2.2–2.4) between a backend's callbacks or
threads and the consumer's executor. One allocation per exchange carries head, body queue, flow control and
the total deadline. It uses `rt` only for `rt::sleep_until` (deadline timer) whose waker is the exchange
itself, so expiry runs on `rt`'s timer thread with no task and no consumer polling.

`rt` APIs used by `net` overall: `rt::sleep`/`sleep_until`/`timeout` (deadlines, WS close, connect_ws),
`rt::spawn` and `rt::spawn_blocking` (Alt-Svc load/save on the blocking lane; `JoinHandle::is_finished` +
noop-waker poll to settle), `rt::sync::oneshot` (wrapped as `util::oneshot`: `complete(&self)` first wins,
dropped sender → `Cancelled`), `rt::os_callback` (OS callback bodies: panic containment + batched wakes),
`rt::run` (tests/examples). Windows Winsock stack runs entirely on `rt`'s reactor; WinHTTP callbacks only
wake `rt` tasks. Measured: `rt`'s async lane on a private thread pool made WinHTTP 64-way 10.5k → 78k req/s.

## 8. Invariants worth proving, fuzzing, or checking under DST

Already proven / tested in the reference (keep and extend):
- Kani: `sse::lines_split_invariant` (every 4-byte input over `{\r,\n,a}`, every cut, same lines);
  `policy::redirect_decision_total` (any status/hops/max/method: `Follow ⇒ hops < max ∧ status ∈ {301,302,303,307,308}`,
  `TooMany ⇒ hops ≥ max ∧ max > 0`); `altsvc::parse_total` (8 arbitrary bytes never panic);
  `util::parse_status_line_total` (code ≤ 999); `util::append_header_line_total` (≤ 1 field added).
  Backend proofs: QUIC `decode_pn_total`, native WS `frame_head_total`/`encode_head_lengths`, h2 `unpad_in_bounds`.
- Exhaustive: SSE line model, all `{\r,\n,a}` inputs ≤ 6 bytes, every cut.
- Seeded xorshift "fuzz" tests: SSE token streams (4000 streams, random cuts 1–9 bytes and byte-at-a-time,
  limits 24 and 1 MiB: events, last id, retry, and error outcome identical); proxy URL parse total + Display
  round-trip (20k); Alt-Svc parse + file load total, one entry per origin, ≤ 64 (20k).

Properties to carry into the rewrite (sans-IO state machines make these direct):

| # | Property | Technique |
|---|---|---|
| 1 | SSE: output events, `last_event_id`, `retry`, and error-or-not are independent of chunk boundaries (any partition, incl. empty chunks and splits inside CRLF and BOM) | proptest/fuzz differential vs whole-buffer; Kani on small alphabets |
| 2 | SSE: never allocates more than ~7×max per event; never panics; line > max always errors | fuzz with `max` small |
| 3 | SSE: `id` with NUL never changes state; cursor moves only at blank lines; EOF mid-block reverts `last_id` | model-based test vs a naive WHATWG reference parser |
| 4 | LineDecoder: split invariance; CR-before-LF stripped across a chunk boundary; cap checked before copy (carry ≤ max+1) | fuzz differential |
| 5 | Frames: fused after error/end; `finish` called at most once and never after error; error cancels body exactly once; ≤ 256 KiB fed per poll | DST with scripted body |
| 6 | Exchange: no `Ok` after `Err`; after terminal state `poll_next` is `None` forever; every queued byte before a terminal error is delivered; byte count conserved (Σ pushed = Σ popped absent cancel) | loom / DST interleavings of push/poll/close/cancel/expire |
| 7 | Exchange: `cancel` called at most once, never after a clean close/fail, always if consumer drops before terminal (also when control is installed after the drop or after expiry) | loom/DST |
| 8 | Exchange: flow control final level equals state level (`apply_flow` loop); `paused ⇒ buffered ≥ high` was reached; resume iff `buffered ≤ high/4`; with window 3 a 16 KiB push still resumes | loom |
| 9 | Head: last sender dropped without terminal → consumer gets an error (never hangs); fail before head fails head | DST |
| 10 | Deadline: fires without polling; completed body outlives deadline; no timer retained after terminal | DST with virtual clock |
| 11 | Content-Length: clean close with received ≠ expected → Protocol error, except HEAD, 1xx/204/304, Transfer-Encoding present, decoded bodies, `close_withheld` | unit + fuzz on header combos |
| 12 | `expected_len`: agrees with RFC 9110 §8.6 (equal repeated values accepted, conflicting → None, u64::MAX ok, overflow → None) | Kani on small inputs |
| 13 | Redirect: credentials (6 names + any sensitive value) never sent to another origin; body + body headers dropped iff method rewritten to GET; hop count ≤ max | Kani + loopback DST |
| 14 | `resolve_reference` matches the RFC 3986 §5.4 table; result always has authority; total on arbitrary input | fuzz vs a reference URL resolver |
| 15 | `ProxyUrl`: parse total; Display reparses to equal value; never accepts userinfo/path/query; errors never echo input | fuzz |
| 16 | Alt-Svc parse: `H3` only for exact `h3` on the origin port and host; malformed `ma` ≠ `ma=0`; separators inside quotes split nothing | fuzz + Kani |
| 17 | Alt-Svc cache: ≤ 64 entries, ≤ 64 withdrawn, ≤ 64 broken; one entry per origin; withdrawn origins never re-added by a merge; live entries never evicted for loaded ones | model-based test |
| 18 | Penalty: strike increments only for attempts that began at/after penalty end on the same network; penalty duration = 5 min·2^min(k-1,9); network change voids penalties | DST with virtual clock + generation |
| 19 | Persistence: concurrent savers never produce a torn file; save(load(x)) idempotent for unexpired entries; file > 32 KiB ignored | DST with simulated FS (rename atomicity, crash between write and rename) |
| 20 | Header parsing: ≤ 1024 fields, never panics, obs-text kept | fuzz |
| 21 | Response::collect: single chunk zero-copy; capacity ≤ max(2×arrived, 1 MiB) regardless of claimed Content-Length; `BodyLimit` when Σ > max | proptest |
| 22 | WS: close codes accepted/rejected sets identical for send (`Invalid`) and receive (`Protocol`); reason ≤ 123; one-byte payload rejected | Kani (u16 domain is exhaustive) |
| 23 | Debug output of `Request`/`ClientOptions` never contains credential values, URL userinfo, or body bytes | fuzz with planted secrets |

DST seams the reference already has: virtual-clock-able deadline (only `rt::sleep_until`), a single
network-generation counter, a pure backend contract (`start` + `ChunkSender` + `BodyControl`), pure
policy functions (`redirect`, `next_hop`, `target`, `parse`, `curl_gate::*`), and FS I/O isolated in
`altsvc::load`/`save`.

## 9. Tests, fixtures, benchmarks

### 9.1 Unit tests (in-module)

| Module | Tests |
|---|---|
| `lib.rs` | `scheme_detection`, `scheme_normalization`, `default_credentials_hidden_from_debug`, `default_headers_validated`, `prepare_resolves_policies` (base join, fragment strip, GET body dropped, redirects override, total, cookies off, decompress off with caller A-E, UA default, ws mapping) |
| `request.rs` | `encoding_errors_fail_the_call`, `invalid_header_fails_the_call`, `credentials_are_hidden_from_debug`, `debug_redacts_every_path_in` |
| `response.rs` | `reservation_follows_arrival` (≤ 5 growths to 10 MB), `bytes_limited_single_chunk_is_not_copied`, `head_validates_status` |
| `error.rs` | `io_roundtrip_keeps_kind_and_code`, `backend_codes_are_not_os_codes` |
| `options.rs` | `setters_set_and_defaults_hold`, `network_access_defaults` |
| `policy.rs` | `proxy_url_parse_is_total`, `bypass_patterns`, `redirect_method_rewrite_and_strip`, `proxy_parsing`, `decoded_headers_stripped`, `location_resolution`, `resolves_references`, `rfc3986_reference_examples`, `websocket_targets`, `origins_normalize` |
| `reactor.rs` | `pressure_high_then_low`, `tiny_window_still_resumes`, `coalesces_small_chunks_and_passes_large`, `no_ok_after_err_or_close`, `drop_before_end_cancels_once`, `drop_after_close_does_not_cancel`, `control_installed_after_consumer_drop_cancels`, `terminal_state_releases_control`, `last_sender_drop_fails_stream`, `concurrent_push_pop_accounting` (thread, 200k bytes, window 64), `head_then_body_and_push_levels`, `fail_before_head_fails_head`, `deadline_fails_head_with_total_timeout`, `deadline_cancels_control_installed_after_expiry`, `deadline_fires_without_polling`, `completed_body_outlives_deadline`, `repeated_lengths_are_one_length`, `withheld_body_ends_clean`, `finished_body_unregisters_its_deadline`, `content_length_mismatch_fails_close`, `decoded_headers_follow_head_info`, `cancel_releases_backend_now`, `version_from_head_or_late_report`, `body_is_send_sync`, Winsock-only `quiet_batch_wakes_once` |
| `frames.rs` | `lines_split_anywhere_decode_the_same`, `feeding_early_keeps_line_boundaries`, `line_cap_checked_before_copying`, `frames_fuse_after_an_error`, `a_frameless_poll_yields_after_its_budget`, `line_cap_holds_across_chunks`, `frames_end_with_the_unterminated_line` |
| `sse.rs` | `lines_split_invariant_exhaustive`, `random_streams_split_invariant`, `basic_event_multi_data`, `all_line_endings_and_mixed`, `cr_then_lf_across_chunks_is_one_line_end`, `bom_stripped_once`, `fields_without_colon_space_and_comments`, `no_dispatch_without_data_and_event_resets`, `id_rules`, `fields_survive_chunk_boundaries`, `last_event_id_commits_at_dispatch`, `empty_event_type_is_the_default`, `retry_rules`, `unterminated_event_discarded_at_eof`, `non_utf8_data_kept_verbatim`, `line_without_terminator_is_capped`, `large_events_share_the_chunk_small_ones_are_inline`, `pull_one_event_at_a_time_and_feed_before_drain`, `stream_over_body`, `terminal_error_releases_the_transfer` |
| `codec.rs` | `text_keys_borrow_as_str`, `text_roundtrip_zero_copy`, `codec_by_reference` |
| `ws.rs` | `close_codes`, `peer_close_and_data` |
| `altsvc.rs` | `parses_rfc_forms`, `parse_and_load_are_total`, `failed_h3_is_broken_until_it_works_or_the_network_changes` (simulates network change by editing the entry's generation), `cache_learns_and_clears`, `cache_is_bounded`, `store_round_trips` (two clients merge, withdrawal persists, absurd expiry no panic), `stale_copies_never_win`, `relative_dir_is_under_user_cache` |
| `util.rs` | `header_line_edge_cases`, `head_field_cap` (40k lines → error at 1024), `redacted_url`, `status_line_parsing`, waiter slot tests, `oneshot_first_completion_wins`, `oneshot_sender_drop_cancels` |
| `curl_gate.rs` | `version_table_matches_release_numbers`, `http3_needs_fallback_capable_curl_and_https`, … |

Tests share real temp dirs (`std::env::temp_dir()/net-altsvc-<pid>`) and the real process-wide network
generation (parallel tests share it, hence the simulated change) — both are DST targets in a rewrite.
Backend tests (ignored where they need the network): Windows `platform/windows/tests.rs` and
`native/loopback.rs` (loopback servers: framing, keep-alive reuse, redirects, timeouts, cancellation,
Negotiate, public h3 servers ignored), Linux `linux.rs` (one ignored test needs `cc` + libcurl headers).

### 9.2 Integration tests (`crates/net/tests/`)

| File | Scope |
|---|---|
| `fixtures_matrix.rs` | no network: SSE fixture (`event: x\ndata: one\ndata: two\n\n:comment\n\ndata: z\n\n` → 2 events), WHATWG endings (`\xEF\xBB\xBFid: 1\rdata: a\r\ndata: b\n\nretry: 10\ndata: c\r\r` → `a\nb` id 1, then `c` retry 10 type message), `Text`/WS codec, `Request::text`, consumer serde JSON codec through `Request::encoded`/`Decode`/`WsMessage::decode`, `build` validation of headers and base URLs (rejects `relative/path`, `ftp://…`, `https:///no-host`, `?`, `#`; accepts `https://api.example`, `HTTP://api.example:8080/v1/`, `wss://h/ws`), invalid scheme fails `send` without I/O, `BodyStream::empty` ends |
| `loopback_policy.rs` | §3.8 (Windows + Linux) |
| `apple_smoke.rs` | ignored, network: GET example.com, httpbin stream through `events()` |
| `android_shim.rs` | committed `shim.dex` intact (Adler-32 header check) and stamped with FNV-1a64 of `Shim.java` (CR stripped); ignored `regenerate` needs `ANDROID_HOME`, API ≥ 34, JDK 17+ |

### 9.3 Examples

Only `examples/pgo-train.rs` (repo root): PGO training workload. Loopback HTTP/1.1 keep-alive server; `net`
phase: 300 sequential GETs, 64 tasks × 40 GETs, 8 × 4 MiB bodies, 20 chunked, 5 × SSE of 2000 events,
100 JSON POSTs, 50 redirects, plus timeouts and refused connections; then `rt`, `find`, and the harness binary.
README references `examples/rt_parallel.rs`, which does not exist.

### 9.4 Measured numbers (all Windows 11, x86_64, 16 logical; no Linux/macOS net numbers recorded)

`bench/RESULTS.md` (2026-11-18, WinHTTP default, 5 runs median):

| Scenario | net | best other |
|---|---|---|
| seq keep-alive GET | 1,581 req/s, 1.63 M cycles/op, p50 595 µs, 9 threads, 9.4 MB RSS | ureq 4,066 req/s |
| conc 64-way | 5,248 req/s, 1.36 M cycles/op, 30 threads | hyper 15,687 req/s |
| big 4 MB | 1,102 MB/s | hyper 1,238 MB/s |
| sse | 3.6 M events/s, 787 cycles/op | isahc 5.0 M/s |
| ws echo 32 B | 30k msg/s, p50 32 µs | tungstenite 44k/s, 22 µs |
| tls_ws | 25.9k/s, p50 37 µs | tungstenite 40k/s |
| cold `main_ms` | 28.2 ms | minreq 4.5 ms |

(These predate later fixes: rt private pool, 64 KiB bulk reads, idle-pool fix.) DECISIONS §3 (2026-11-20):

| Scenario | WinHTTP | Winsock |
|---|---:|---:|
| 64-way req/s / CPU per req / private | 42k / 211 µs / 63 MB (settles 9.6 MB) | 62k / 78 µs / 13 MB (settles 2.2 MB) |
| 64-way TLS req/s / private | 38k / 79 MB | 55k / 16 MB |
| sequential CPU per req | 89 µs | 22 µs |
| 4 MB download (before bulk reads) | 934 MB/s | 2,017 MB/s |
| agent turn Mcycles / idle wakeups/s / soak B/turn | 129 / 0.89 / 672 | 81 / 0.30 / 308 |
| cold start ms from main to first event | ~53 | ~22 |
| idle private / handles | 3.3 MB / 366 | 1.8 MB / 163 |

`bench/H3_RESULTS.md` matrix (2026-11-21), selected: SSE 100k events: WinHTTP h1 220 cycles/event
(22.7 M events/s), Winsock h1 164 cycles/event (17.2 M/s); cold first GET incl. handshake: WinHTTP 24–30 ms,
Winsock 7–9 ms; Winsock own h3 64-way: 1 QUIC connection vs WinHTTP's 58. Size (`bench/SIZE_RESULTS.md`,
`net-ref` program): linking net costs 232 KB (WinHTTP, O3) to 170 KB (all `"z"`); Winsock 493 KB → 334 KB.
Optimization rejections relevant to net: `#[cold]` on cold fns (+512 B), a `net-policy` crate split (−1.5 KB,
three dependency inversions), `http` at `"s"` (−3.5 KB, inconclusive speed).

Bench noise (OPTIMIZATION.md): A/A net seq ±4%, conc ±3–4%, TLS handshakes ±11–20%; use paired,
interleaved runs and report resolution.

## 10. Known limitations / TODOs

- Apple: `Http1` → `Unsupported`; no connect-phase timeout; `Response::version()` is `None` until body end;
  plain HTTP proxies only; ping/pong send unsupported; Alt-Svc owned by CFNetwork (`alt_svc_dir` unused).
- WinHTTP: no control-frame send; ignores `Alt-Svc` (core cache); a request on a closing keep-alive
  connection can lose all callbacks (DECISIONS §5, ~1 in 1,500–4,000 at the close; mitigated by holding the
  connect deadline until the head is written → `Timeout{Connect}` after 60 s, not resent); 64-way private
  memory transient (~70 MB for 0.5 s); `net` costs ~16% more cycles/seq request than sync WinHTTP (wake hop).
  Per-request h3 dialing: cold 64-way opened 45–64 QUIC connections until dial coalescing (`dial.rs`).
- Linux: no data-cost signal; WebSocket needs curl ≥ 7.86 with `ws`; `https://` proxies need HTTPS-proxy
  curl; redirects HTTP(S) only; curl must have async DNS; a host alternating routes reads as network change.
- Android: no WebSocket; `connect`/`idle` only on the `HttpURLConnection` fallback; a 3xx not followed
  arrives without body; cookie-off on fallback with app CookieHandler → `Unsupported`.
- Alt-Svc: only `h3` on the origin's own host:port is usable (protocol flags dial the origin authority); a
  redirected exchange gives no h3 evidence; save is detached on drop (may be lost at exit); across processes
  last rename wins; penalties not persisted.
- Backpressure overshoot is backend-defined (Apple/Android async; curl one callback over).
- Deferred (DECISIONS §6): PAC per-URL granularity and proxy-config invalidation; SSE and read-buffer
  retention; bounding connection counts; h2 connection credit recovery. Process durability/sessions researched,
  not built. Open gates for making Winsock default: Kerberos against a real domain, per-URL PAC/WPAD, agent
  workload with trusted certs and real h2 servers; Winsock is under 500 KB only on nightly.
- Stale doc: `reactor.rs` still calls the Winsock inflate queue unbounded though DECISIONS §6 records the fix;
  README cites a missing `examples/rt_parallel.rs`.
- Planned: `#[optimize(size)]` + `#[inline(never)]` on cold `net` functions once MSRV is Rust 1.101
  (measured −5.6 KB default / −25.6 KB Winsock on nightly).
