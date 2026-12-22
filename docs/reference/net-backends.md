# `net` OS backends: reference for re-implementation

Source: the reference repo's `crates/net/src/platform/` (`linux.rs`, `curl_gate.rs`,
`apple/{mod,bridge}.rs`, `windows.rs`, `windows/{ffi,transfer,ws,dial,proxy,vecmap,tests}.rs`),
plus `docs/DECISIONS.md` §3, §5, §7–§9 and `bench/*.md`. This document describes how
the original behaves. It is not a design for the new implementation, but §8 lists the
seams a sans-IO, DST-tested rewrite has to keep.

Selection is compile-time (`cfg`, no `dyn` transport):

| Target | Primitive | Threads owned by `net` |
|---|---|---|
| Linux | `libcurl.so` via `dlopen` (no link-time dep): one multi handle + one reactor thread per client | 1 (`net-curl`, 512 KiB stack) |
| Apple | `NSURLSession` + serial delegate `NSOperationQueue` | 0 (Foundation's) |
| Windows (default) | WinHTTP async callbacks (`WINHTTP_FLAG_ASYNC`) | 0 (WinHTTP's I/O threads) |
| Windows `winsock-transport` | own h1/h2/ws/h3 over Winsock + SChannel; WinHTTP only resolves proxies | 0 (on `rt`'s reactor) |
| Android | JNI → `HttpEngine` (DEX shim) / `HttpURLConnection` | worker pool |

---

## 0. Shared backend contract (core side, all backends)

### 0.1 Inputs: `Prepared`
The core resolves every policy before the backend sees the request:

| Field | Meaning |
|---|---|
| `method`, `url` (absolute, no fragment; `http(s)` for `start`, `ws(s)` for `connect_ws`), `uri` | |
| `headers` | caller headers merged with client defaults, `User-Agent` included (backends set no agent string) |
| `body: Option<Bytes>` | non-empty body, in memory (no streaming upload) |
| `redirects: Redirects { max }` | `follows()` = max > 0 |
| `timeouts: EffectiveTimeouts { total: Option, connect: Duration, idle: Option }` | `connect` defaults to `DEFAULT_CONNECT` = **60 s** (WinHTTP's own default, not curl's 300 s) |
| `use_cookies: bool` | |
| `decompress: bool` (not Apple/Android) | caller set no `Accept-Encoding`: ask for compression and decode |
| `h3: bool` (not Android) | try HTTP/3 for this origin (`Http3` pref, or a core-learned Alt-Svc on Windows/Linux, minus `altsvc` penalties) |

### 0.2 Outputs: `ChunkSender` (backend → consumer)
- `start(req, tx)` hands the transfer off and returns. `Err` from `start` = nothing started.
- The backend calls `tx.set_control(Arc<dyn BodyControl>)` once, then `tx.respond_with(head, HeadInfo { url, decoded, connection })`, then `tx.push(bytes)` repeatedly, and ends with `tx.close()` or `tx.fail(err)`. `fail` before the head fails the head too. Dropping the last sender without either fails both, so the consumer never hangs.
- `HeadInfo.url`: the effective URL after native redirects (`None` if none were followed). `decoded`: the stack decoded the body, so the core strips `Content-Encoding`/`Content-Length`. Set `false` if the OS already normalized the headers (WinHTTP). `connection`: `Pooled`/`Dialed` (curl only, used by Alt-Svc/H3 penalty logic).
- `tx.set_version(v)` may come after the head (Apple: metrics arrive after the body).
- `push` returns `Pushed::Queued`, `Pushed::Paused` (queued, and the window is now full), or `Pushed::Closed` (consumer gone: abort).
- `tx.room()` is the bytes left in the window. `tx.is_closed()` / `tx.is_paused()` can be polled from callbacks.
- On a clean `close`, the core checks any remaining `Content-Length`. A short or long body becomes an error, so a truncated response is never a success on any backend.

### 0.3 Flow control and cancellation (`BodyControl`)
- `HIGH_WATER` = **256 KiB** unread: `set_paused(true)`. When the consumer drains to **¼ (64 KiB)**: `set_paused(false)`. The calls are level-triggered. The core re-checks the level after each call, so the last call always carries the current level.
- `COALESCE_MAX` = 16 KiB. Smaller pushes are copied into a coalescing tip. Larger ones stay separate and zero-copy.
- `cancel()` runs at most once: when the consumer goes away before EOF (the `send` future, `Response` or `BodyStream` is dropped) or the total deadline passes.
- Both may be called on **any thread**: the backend's callback thread, or the consumer's executor. They must only signal (an atomic, a command to the backend's own thread, or a thread-safe OS call) and never block. No core lock is held during these calls, so re-entering the sender is allowed.
- The core drops the control at the terminal state, which breaks the `ctx → sender → control → ctx` cycle.
- The **total** deadline is enforced by the core: an `rt` timer registered on the exchange itself fires without any polling, fails the head or body with `Timeout{Total}`, and calls `cancel()`. Bytes already queued are still delivered first.

How far past HIGH_WATER each backend can overshoot: WinHTTP at most one read (each read is sized to `room`); curl one callback's worth; Apple and Android hear the level asynchronously, so data already requested still arrives; the Winsock decoder was the known unbounded case, since fixed (DECISIONS §6).

### 0.4 Error enum (`NetError`, `#[non_exhaustive]`, `Clone + Eq`)
`Timeout{phase: Connect|Idle|Total}`, `Dns(String)`, `Connect(String)`, `Tls(String)`,
`TooManyRedirects`, `BodyLimit(u64)`, `Cancelled`, `Invalid(String)`,
`Unsupported(&'static str)`, `Protocol(String)`, `Io(IoError{kind, raw_os_error, message})`,
`Backend{domain: &'static str, code: i64, message}`. Backend domains used: `"curl"`,
`"libcurl"` (multi failures), `"NSURLErrorDomain"`, `"WinHTTP"`.

### 0.5 Shared helpers and constants
- `rt::os_callback(f) -> Option<R>`: every OS callback body runs inside it. It contains panics (`None` = panicked) and batches wakes until the callback returns. Each backend returns its own failure value on `None` (curl returns 0, which aborts the transfer).
- `policy::redirect(...)` / `policy::next_hop(...)`: one redirect policy for all backends (method rewrite, hop limit, credentials kept on their origin). `CREDENTIAL_HEADERS` = `authorization, cookie, proxy-authorization, x-api-key, api-key, x-goog-api-key`, plus any header value marked `set_sensitive`. `BODY_HEADERS` = `content-type, content-length, content-encoding, content-language, content-location` (dropped when a redirect drops the body).
- `MAX_HEAD_FIELDS` = 1024. `HeaderMap` would panic past 32,768 names, which a server could choose.
- WebSocket: `CLOSE_TIMEOUT` = 10 s for the whole close handshake; `CLOSE_TOO_BIG` = 1009; `max_ws_message` comes from `ClientOptions`. `crate::ws::received(msg)` validates (UTF-8 of text, etc.); `parse_close` / `close_status` validate close frames. Close codes and reasons are validated by the core before `close(code, reason)`.
- `crate::network::changed()` advances a process-wide generation that voids HTTP/3 penalties (and, on Winsock, pooled connections).

### 0.6 Cross-backend policy mapping (from `platform/mod.rs`)

| Policy | Apple | WinHTTP | curl | Android |
|---|---|---|---|---|
| `timeouts.total` | core `rt` timer | core | core | core |
| `timeouts.connect` | none (no connect-phase knob) | own `rt` timer until the request head is written | `CONNECTTIMEOUT_MS` | `setConnectTimeout` (fallback only) |
| `timeouts.idle` | `timeoutInterval` | own `rt` timer per receive wait (WinHTTP's own ticks at 4 s); also the send timeout for the handshake | `LOW_SPEED_LIMIT=1` + `LOW_SPEED_TIME` | `setReadTimeout` (fallback) |
| redirects | delegate + `policy::redirect` | `MAX_HTTP_AUTOMATIC_REDIRECTS` + `REDIRECT` callback strips credentials | core: `policy::next_hop`, a new easy handle per hop | `onRedirectReceived` |
| decompress | always on (`decoded: true`) | `DECOMPRESSION` flags (`decoded: false`, headers already normalized) | `ACCEPT_ENCODING ""` (`decoded` = this build handles the coding) | engine decodes / fallback strips |
| `h3` | `assumesHTTP3Capable`, else CFNetwork discovery | per-request `ENABLE_HTTP_PROTOCOL` H2\|H3 | `CURL_HTTP_VERSION_3` (≥ 7.88, https) | engine's own |
| failed h3 | CFNetwork's | QUIC dialed per request; core penalty | another version on a new connection (`HeadInfo::connection`) | engine's |
| network change | none | `NotifyUnicastIpAddressChange` add/delete + resume from sleep | a new connection's local address differs | none |
| proxy | session dictionary (`https://` proxy → `Unsupported`) | named proxy + bypass (`https://` → `Unsupported`) | `PROXY`/`NOPROXY` (`https://` → `CURLPROXY_HTTPS` if the build has HTTPS-proxy support) | `java.net.Proxy` |
| expensive/constrained | session config | connectivity hint checked at `start` | none | `ConnectivityManager` |
| negotiated version | task metrics after the body | head (`HTTP_PROTOCOL_USED`) | `CURLINFO_HTTP_VERSION` | ALPN / status line |
| `network_qos` | `networkServiceType`, queue QoS | Background → `TCP_PRIORITY_HINT` (LEDBAT) | reactor thread QoS | `setPriority` |

---

## 1. Linux: libcurl via `dlopen`

### 1.1 Loading, versions, symbols
- Candidates, tried in order: `libcurl.so.4`, `libcurl-gnutls.so.4`, `libcurl.so` (via `dlopen2::Container<Syms>`). A library that is missing is skipped. One that opened but does not qualify is recorded as a refusal and the next is tried. If no library opened: `NetError::Io("dlopen libcurl: ...")`. If every library that opened was refused: `Unsupported("no usable libcurl (need ≥ 7.68.0 with asynchronous DNS): <each refusal>")`. The message is leaked once per process.
- The `Api` is loaded once per process in a `OnceLock<Result<Api, NetError>>`, and the library is never unloaded.
- Refusal rules: `version_num < 0x074400` (7.68), or `features & CURL_VERSION_ASYNCHDNS (1<<7) == 0`. A synchronous resolver is refused because with `NOSIGNAL` a lookup cannot time out and would block the single reactor thread.
- `curl_global_init(CURL_GLOBAL_DEFAULT=3)` is called once, inside the `OnceLock`. Before 7.84 it is not thread-safe against another library initialising curl at the same moment. The original accepts that risk rather than raise the floor (7.84 would drop Ubuntu 20.04, Debian 11 and RHEL 9).
- Variadic `curl_easy_setopt`, `curl_easy_getinfo`, `curl_multi_setopt` and `curl_share_setopt` are declared as C variadics. Calling a variadic through a non-variadic pointer is UB on some ABIs.

Required symbols: `curl_global_init, curl_version_info, curl_easy_init, curl_easy_cleanup, curl_easy_pause, curl_easy_setopt, curl_easy_getinfo, curl_easy_strerror, curl_slist_append, curl_slist_free_all, curl_multi_init, curl_multi_cleanup, curl_multi_add_handle, curl_multi_remove_handle, curl_multi_perform, curl_multi_info_read, curl_multi_setopt, curl_share_init, curl_share_cleanup, curl_share_setopt`.
Optional symbols: `curl_multi_poll` and `curl_multi_wakeup` (required in practice, refused if absent), and `curl_ws_send` / `curl_ws_recv`. The ws symbols are cleared unless the version is ≥ 7.86 **and** `"ws"` appears in `version_info->protocols`: builds from 7.86 to 8.10 without the experimental option export stubs that return `CURLE_NOT_BUILT_IN`.

`VersionInfo` is read only through its age-0 fields (`age, version, version_num, host, features, ssl_version, ssl_version_num, libz_version, protocols`).

Capability gates (`curl_gate::since`, `version_num` = `0xMMmmpp`):

| Const | Version | Enables |
|---|---|---|
| `FLOOR` | 7.68.0 | `multi_poll` (7.66), `multi_wakeup` (7.68) |
| `PREREQ` | 7.80.0 | `CURLOPT_PREREQFUNCTION`, used for the connect/idle phase split |
| `WEBSOCKET` | 7.86.0 | `curl_ws_*` (experimental until 8.11) |
| `H3_FALLBACK` | 7.88.0 | `CURL_HTTP_VERSION_3` falls back to TCP (7.87 was h3-only, so never used there) |
| `SHARED_RECV_BUFFER` | 8.7.0 | set `CURLOPT_BUFFERSIZE` = 64 KiB (transfers borrow the multi's buffer) |
| `EARLY_DATA` | 8.11.0 | `CURLSSLOPT_EARLYDATA` |

Feature bits read: `LIBZ 1<<3, ASYNCHDNS 1<<7, HTTP2 1<<16, HTTPS_PROXY 1<<21, BROTLI 1<<23, HTTP3 1<<25, ZSTD 1<<26`.

All constants are hand-copied numbers. An `#[ignore]` test (`constants_match_curl_h`) compiles every `const CURL*` against the installed `curl/curl.h` with `cc` and expects more than 60 constants. Keep an equivalent check.

Option numbers used:
```
LONG:    LOW_SPEED_LIMIT 19, LOW_SPEED_TIME 20, NOBODY 44, POST 47, SSL_VERIFYPEER 64,
         FORBID_REUSE 75, SSL_VERIFYHOST 81, HTTP_VERSION 84, BUFFERSIZE 98, NOSIGNAL 99,
         CONNECT_ONLY 141, CONNECTTIMEOUT_MS 156, TCP_KEEPALIVE 213, TCP_KEEPIDLE 214,
         TCP_KEEPINTVL 215, SSL_OPTIONS 216, PIPEWAIT 237, SUPPRESS_CONNECT_HEADERS 265
OFF_T:   POSTFIELDSIZE_LARGE 30120
STRING:  URL 10002, PROXY 10004, COOKIEFILE 10031, CUSTOMREQUEST 10036,
         ACCEPT_ENCODING 10102, NOPROXY 10177            (curl copies these)
POINTER: WRITEDATA 10001, ERRORBUFFER 10010, POSTFIELDS 10015 (NOT copied), HTTPHEADER 10023,
         HEADERDATA 10029, SHARE 10100, PRIVATE 10103, PREREQDATA 10313
FUNC:    WRITEFUNCTION 20011, HEADERFUNCTION 20079, PREREQFUNCTION 20312
INFO:    PRIVATE 0x100000+21, LOCAL_IP 0x100000+41, RESPONSE_CODE 0x200000+2,
         OS_ERRNO 0x200000+25, NUM_CONNECTS 0x200000+26, HTTP_VERSION 0x200000+46,
         ACTIVESOCKET 0x500000+44, PRETRANSFER_TIME_T 0x600000+53
MULTI:   CURLMOPT_MAX_HOST_CONNECTIONS 7;  CURLMSG_DONE 1
SHARE:   CURLSHOPT_SHARE 1; CURL_LOCK_DATA_COOKIE 2, CURL_LOCK_DATA_SSL_SESSION 4
misc:    CURL_WRITEFUNC_PAUSE 0x10000001, CURLPAUSE_CONT 0, CURL_WAIT_POLLIN 1, POLLOUT 4,
         CURL_HTTP_VERSION_{NONE 0, 1_1 2, 2TLS 4, 3 30}, CURLSSLOPT_EARLYDATA 1<<6,
         CURL_ERROR_SIZE 256, CURLWS_{TEXT 1, BINARY 2, CONT 4, CLOSE 8, PING 16, PONG 64}
```
`WsFrame` is `#[repr(C)] { age: c_int, flags: c_int, offset: i64, bytesleft: i64, len: usize }`.

### 1.2 Threading model: one reactor per `PlatformClient`
- `PlatformClient::new` only calls `curl()?` to check that the library loads. The reactor starts lazily on the first `start` / `connect_ws`.
- `spawn_reactor`: `curl_multi_init`, then `CURLMOPT_MAX_HOST_CONNECTIONS` if `max_connections_per_host` is set, then `Shares::new`, an `mpsc::channel<Cmd>`, and `Arc<Handle { cmd: Sender, wake: Mutex<Option<MultiPtr>> }>`. The thread is named `net-curl` with a 512 KiB stack and calls `qos::set_current(options.network_qos)` first (Linux maps the QoS class to niceness / `SCHED_IDLE|BATCH` / uclamp / timer slack in one `sched_setattr`).
- Cross-thread posting: `Handle::post(cmd)` sends on the channel, then, while holding the `wake` lock and only if it is `Some`, calls `curl_multi_wakeup(multi)`. This is the only curl call made off the reactor thread (documented thread-safe). The `Mutex<Option<MultiPtr>>` prevents a wakeup after `curl_multi_cleanup`.
- `Cmd` = `Start(TransferBox) | Flow(id) | Cancel(id) | WsConnect(Box<Ws>) | Ws(id, WsOp::{Send(Bytes, flags, oneshot) | Want}) | WsDrop(id) | Shutdown`.
- Loop (`Reactor::run`). Each turn runs inside `rt::os_callback`; a panic ends the reactor, and live transfers then fail through their dropped senders:
  1. Apply at most `COMMANDS_PER_TURN = 64` commands with `try_recv`. If more are waiting, `backlog = true`.
  2. `curl_multi_perform`, then `drain_done` (`curl_multi_info_read` for `CURLMSG_DONE`; the id comes from `CURLINFO_PRIVATE`), then `service_ws`.
  3. Rebuild the extra fds: each open WebSocket with `want != 0` becomes `WaitFd { fd: sock, events: want }`.
  4. `curl_multi_poll(multi, fds, n, timeout = backlog ? 0 : INT_MAX, &numfds)`. curl shortens the wait to its own next timeout, and `curl_multi_wakeup` interrupts it.
  5. A `CURLMcode > 0` from perform or poll calls `fail_all`. It sets `wake = None` first, so the client's next request starts a fresh reactor. Then every transfer fails with `Backend{"libcurl", rc, "<api> failed"}` and every socket is killed. The reactor exits rather than spin. (`-1` / `CALL_MULTI_PERFORM` is not a failure.)
- `PlatformClient::handle()`: if a runtime exists and `wake` is still `Some`, it is reused. Otherwise the old thread is joined and a new reactor spawned.
- **Shutdown ordering.** `Drop for PlatformClient` posts `Shutdown`, which sets `closing = true`. The reactor exits only when `closing && http.is_empty() && ws.is_empty()`: every live body or socket holds an `Arc<Handle>`, so the reactor outlives the last `Client` until they end. The drop joins the thread only if `Arc::strong_count(handle) <= 2` (client + reactor), meaning nothing is in flight; otherwise it does not block. `Drop for Reactor`: `wake = None`; for each transfer, `multi_remove` then `finish(CURLE_ABORTED_BY_CALLBACK)` (a pending redirect hop fails `Cancelled`); for each WebSocket, `multi_remove` then `kill(Cancelled)`; then `curl_multi_cleanup`; then `share_cleanup` of both shares. The multi and shares are also freed if the thread never started, since a failed spawn drops the reactor unrun.

### 1.3 Share handles (TLS sessions, cookies)
- A multi already shares connections and DNS. `Shares { plain, jar }`: `plain` shares `SSL_SESSION`; `jar` (only if `options.use_cookies`) shares `SSL_SESSION | COOKIE`. Either can be null on OOM, which just means no sharing.
- No lock callbacks are installed, so shares are touched **only on the reactor thread**: `attach_share` runs inside `Reactor::add` / `WsConnect`, not at build time.
- A request with `use_cookies` uses `jar` (`Jar::Join`), otherwise `plain`. Attaching a cookie-sharing handle turns cookies on for that easy handle, which is why there are two shares.
- Per easy handle with `use_cookies`: `COOKIEFILE ""` enables the in-memory engine with no disk jar (`str_if_built`, so a build without cookies still works).

### 1.4 Per-transfer easy setup (`transfer()`; one easy handle per **hop**)
`Easy::new` runs `curl_easy_init` and then always sets `NOSIGNAL=1`. In order:

| Setting | Value / rule |
|---|---|
| headers | `curl_slist` of `name: value` lines; an empty value uses curl's `name;` syntax; NUL bytes → `Invalid` |
| `Expect:` | appended (empty, which suppresses it) when body > `EXPECT_THRESHOLD` = 1024 and the caller set no `Expect`: avoids a 100-continue round trip or a 1 s stall |
| `URL` | `req.url` |
| `PRIVATE` | transfer id as a pointer value (never dereferenced) |
| `ERRORBUFFER` | 256-byte heap block owned by the transfer (`ErrBuf`, `Box::leak`ed and freed after the easy) |
| `WRITEFUNCTION/WRITEDATA`, `HEADERFUNCTION/HEADERDATA` | `write_cb` / `header_cb`, userdata = `*mut Transfer` |
| `PREREQFUNCTION/PREREQDATA` | only on ≥ 7.80; sets `connected = Some(true)` |
| `HTTPHEADER` | the slist (owned by the transfer, freed after the easy) |
| method | GET: nothing; HEAD: `NOBODY=1`; POST: `POST=1`; other: `CUSTOMREQUEST` |
| body | `POSTFIELDS` = pointer into `req.body` (**not copied**: the `Bytes` lives in the transfer) + `POSTFIELDSIZE_LARGE` |
| empty body | for every method except GET/HEAD: `POSTFIELDS=""`, size 0, so `Content-Length: 0` is sent (a POST without POSTFIELDS would read stdin) |
| `ACCEPT_ENCODING ""` | if `req.decompress`: every coding the build supports |
| `HTTP_VERSION` | `curl_gate::http_version`: `Http1` → `1_1`; else h3 if `req.h3 && https && ≥7.88 && HTTP3 feature` → `3`; else `2TLS` if the HTTP2 feature is present; else `NONE` |
| `PIPEWAIT=1` | when the version is 2TLS or 3 (prefer multiplexing over new connections) |
| `BUFFERSIZE` 64 KiB | ≥ 8.7 only |
| `SSL_OPTIONS=EARLYDATA` | ≥ 8.11 && GET/HEAD && https (RFC 8470: replay-safe only) |
| `SUPPRESS_CONNECT_HEADERS=1` | proxy CONNECT response heads are not delivered |
| `TCP_KEEPALIVE=1, KEEPIDLE=KEEPINTVL=120` | curl's 60 s default would wake the radio on pooled sockets; curl's 118 s MAXAGE drops idle connections first anyway |
| `FORBID_REUSE=1` | if the request carries `Connection: close` |
| timeouts | `CONNECTTIMEOUT_MS` = connect clamped to `1..=i32::MAX` ms; if idle: `LOW_SPEED_LIMIT=1`, `LOW_SPEED_TIME=ceil(idle s)` |
| TLS insecure (test builds only) | `SSL_VERIFYPEER=0`, `SSL_VERIFYHOST=0` |
| proxy | see 1.6 |

### 1.5 Head, body, backpressure
- `header_cb`: while `head_pending`, each line goes to `header(t, line)` inside `os_callback`; a failure calls `tx.fail` and returns 0, which aborts. Lines after the head (trailers) are ignored.
  - The head is bounded: `head_bytes` summed over **all blocks including 1xx** must be ≤ `MAX_HEAD_BYTES` = 256 KiB (Chromium's bound; curl < 8.3 has none, CVE-2023-38039), else `Protocol`. `MAX_HEAD_FIELDS` also applies.
  - A status line starts a new block and clears the headers. A blank line ending a block with status ≥ 200 calls `policy::next_hop(req, hops, code, Location)`: `Some(hop)` sets `t.next` (a redirect), `None` calls `finalize_head()`. 1xx blocks are interim. `TooManyRedirects` comes out of `next_hop`.
- `finalize_head` (once): status from the parsed line, or `CURLINFO_RESPONSE_CODE`. `HeadInfo { url: hops>0 ? Some(req.uri) : None, decoded: decompress && curl_decodes(headers), connection }`. `curl_decodes` is true only if every non-identity `Content-Encoding` is one this build handles (`gzip`/`x-gzip`/`deflate` need LIBZ, `br` BROTLI, `zstd` ZSTD). Older curl passes unknown codings through; newer curl fails the transfer.
- `connection`: `NUM_CONNECTS == 0` → `Pooled`, else `Dialed`, and `LOCAL_IP` is fed to the network-change detector (1.9).
- Version: `CURLINFO_HTTP_VERSION` 1→1.0, 2→1.1, 3→2, 30→3.
- `write_cb` → `write(t, data)`:
  - Redirect body (`t.next` set): read and discard, counting into `head_bytes`. Past `MAX_HEAD_BYTES + MAX_REDIRECT_BODY` (64 KiB), return 0, which drops the connection instead of keeping it (the next hop starts either way).
  - Otherwise `finalize_head()` first, in case the head was not yet delivered.
  - **Backpressure, three-state `Intake`:** `Open`: push; `Pushed::Paused` → `Full` (these bytes were accepted); `Pushed::Closed` → return 0 (`CURLE_WRITE_ERROR` aborts). If the intake is not `Open` → set `Paused` and return `CURL_WRITEFUNC_PAUSE` (curl redelivers the same bytes after unpause). So the callback that fills the window is accepted and the next one is paused: at most one callback's data over the window.
  - Resume: `Control::set_paused(false)` posts `Cmd::Flow(id)`; `set_paused(true)` does nothing, because pausing happens lazily in `write_cb`. `Flow` on the reactor: return early if `intake == Open`, or `tx.is_paused()` (stale), or the previous intake was not `Paused` (it was `Full`: just set `Open`). Otherwise set `Open` and call `curl_easy_pause(easy, CURLPAUSE_CONT)`, which may re-enter `write_cb`. If unpause fails, the transfer is removed and finished with that code, since it would stall forever.
- `Cancel(id)` posts from `BodyControl::cancel`. The reactor removes the easy from the multi and calls `finish(CURLE_ABORTED_BY_CALLBACK)`. A cancelled consumer is closed, so no next hop. A `Start` that arrives after its cancel (`tx.is_closed()`) is dropped in `add`.
- `finish(result)` (the easy is already off the multi, so no callback can alias):
  - With `next` set and the consumer alive: drop the easy first, `next.apply(&mut req, &mut hops)` (the policy rewrites method/body/credentials), and return `NextHop { req, hops, tx }`. `Reactor::follow` builds a new transfer **under the same id**, so flow and cancel keep addressing it.
  - `CURLE_OK`: `finalize_head(); tx.close()`.
  - Else, if the consumer is alive: `tx.fail(t.error(code))`.

### 1.6 Redirects and proxy (core-followed)
- curl never follows redirects (no `FOLLOWLOCATION`). Each hop is a new easy handle built from the policy's next request. Two reasons: credentials stay on their origin on every curl version (curl strips only `Authorization`/`Cookie`, and below 7.83 not on a port or scheme change, CVE-2022-27776), and the proxy route is decided per hop.
- `set_proxy`:
  - `Custom(c)`: host = target host, unbracketed and lowercased. If `c.for_target(target)` is `None` or `c.bypasses(host)` → `PROXY ""` (direct; `str_if_built`). Otherwise `PROXY "<scheme>://<p>"` and `NOPROXY ""`. The empty `NOPROXY` means the `no_proxy` env never applies. curl's own NOPROXY is not used: it has no `<local>` and matches a bare host's subdomains, so the one shared bypass matcher is used instead.
  - The scheme is `http`, or `https` only when `CURL_VERSION_HTTPS_PROXY` is set (`CURLPROXY_HTTPS`), else `Unsupported("https:// proxy (libcurl without HTTPS-proxy support)")`. It never silently falls back to plaintext.
  - `None` → `PROXY ""` (also disables the env). `System` → nothing set, so curl reads the `*_proxy` env vars.

### 1.7 Timeouts and error mapping
- `connect` → `CONNECTTIMEOUT_MS`; `idle` → `LOW_SPEED` (< 1 B/s for the period, whole seconds); `total` is the core's.
- curl reports a single `CURLE_OPERATION_TIMEDOUT` (28), so the phase is inferred: `connected: Option<bool>` is set by `prereq_cb` per hop (≥ 7.80). `Some(true)` → Idle, `Some(false)` → Connect. Without PREREQ, `PRETRANSFER_TIME_T > 0` → Idle (summed over hops; `CONNECT_TIME_T` was rejected because it is TCP only, so a stalled TLS handshake would read as idle).
- Error message: `errbuf` if non-empty, else `curl_easy_strerror`.

| `CURLcode` | `NetError` |
|---|---|
| 28 `OPERATION_TIMEDOUT` | `Timeout{phase}` |
| 6 `COULDNT_RESOLVE_HOST`, 5 `COULDNT_RESOLVE_PROXY` | `Dns` |
| 7 `COULDNT_CONNECT` | `Connect` |
| 35, 60, 58, 59, 77, 80, 82, 83, 90, 91, 98 | `Tls` |
| 42 `ABORTED_BY_CALLBACK`, 23 `WRITE_ERROR` | `Cancelled` |
| 1 `UNSUPPORTED_PROTOCOL`, 3 `URL_MALFORMAT` | `Invalid` |
| 47 `TOO_MANY_REDIRECTS` | `TooManyRedirects` |
| 55 `SEND_ERROR`, 56 `RECV_ERROR` **and** `OS_ERRNO != 0` | `Io(os errno)` |
| everything else (e.g. 92 HTTP/2 stream error, even with a stale errno) | `Backend{"curl", code}` |

`OS_ERRNO` is only trusted for 55/56. For other codes it is stale, for example from a happy-eyeballs attempt that lost. Setopt helpers: `str_if_built` ignores `CURLE_NOT_BUILT_IN` (4) and `CURLE_UNKNOWN_OPTION` (48) for options that only toggle a feature the build lacks; `BAD_FUNCTION_ARGUMENT` (43) stays fatal.

### 1.8 WebSocket (`curl_ws_*`, `CONNECT_ONLY=2`)
- Gate: `connect_ws` returns `Unsupported("libcurl WebSockets (need curl ≥ 7.86 built with ws)")` if `ws_send` / `ws_recv` are absent.
- Setup: a new easy handle with `URL` (`ws(s)://`), `CONNECT_ONLY=2` (WebSocket mode), `PRIVATE=id`, `HTTPHEADER`, `timeouts(connect, idle: None)` (a connect-only handle would trip LOW_SPEED while idle), and `common()` (insecure TLS, proxy, cookies). It is posted as `WsConnect(Box<Ws{ state: Connecting{ headers, reply: oneshot, handle, max_message } }>)`. The reactor attaches the share and calls `multi_add`.
- The **whole handshake** runs under `rt::timeout(connect, rx)`, because curl's connect timeout ends at TCP/TLS and a connect-only handle has no idle bound: a server that takes the upgrade and never answers would hold it forever. A `PendingWs` guard posts `WsDrop(id)` when the future is dropped or times out (`mem::forget` on success).
- Completion (`drain_done` finds the id in `ws` as `Connecting`): clear `HTTPHEADER` to null before freeing the slist. Then: result != OK → mapped error; `RESPONSE_CODE != 101` → `Protocol("websocket upgrade failed: HTTP n")`; else `CURLINFO_ACTIVESOCKET` → `WsOpen`. **The easy stays on the multi while the socket is in use**, because `curl_ws_*` stop working once it is removed.
- The socket's fd is polled as an extra `curl_multi_poll` fd with `want` (`POLLIN` / `POLLOUT`).
- Send: `PlatformWebSocket::send` posts `Ws(id, Send(bytes, flags, oneshot))`. The flags are `TEXT`, `BINARY`, `PING` or `PONG`; `Close` through `send` → `Invalid`. `flush` runs the send queue in order with `curl_ws_send(easy, buf+off, len, &written, fragsize=0, flags)`. `OK` with everything written → the reply completes; `AGAIN` → advance `off`, `want |= POLLOUT`, stop; any other code → `kill(err)`. Frames never interleave: the close is queued behind any frame in flight.
- Receive (cancel-safe): an `Inbox` (`Mutex<InboxState{ ready, end, peer_closed, closing, asked, waiters }>`) is shared between the futures and the reactor. The reactor reads **only while** `end.is_none() && (closing || (ready.is_empty() && waiters non-empty))`. A future parks with `waiters.join(cx, slot)` and posts `WsOp::Want` once per wait (`asked`). A message read for a future that was then dropped stays in `ready` for the next one. A `Parked` guard leaves the waiter list on drop.
  - `curl_ws_recv(easy, buf[16 KiB, lazily allocated], &n, &meta)`: `AGAIN` → `want |= POLLIN`; `GOT_NOTHING` (52) → `kill(Protocol("websocket connection closed"))`; another code → kill with the mapped error; `meta == null` → kill.
  - Control frames (CLOSE/PING/PONG) are reassembled in `ctrl` until `bytesleft == 0`. **curl answers pings itself**, so only CLOSE becomes a message. It is parsed with `parse_close`, the close is echoed with the same code (RFC 6455 §5.5.1), `peer_closed` is set, and `Close` is pushed (which sets `end = closed`).
  - Data: reassembled in `data` until `bytesleft == 0 && !(flags & CONT)`; the type comes from the first frame's flags. If `data.len() + chunk > max_message`, queue a close with 1009 and `fail(BodyLimit)` (the socket then only flushes). A complete message goes through `ws::received` (UTF-8 check); an error kills the socket.
- `close(code, reason)`: within `CLOSE_TIMEOUT` (10 s), `op_send(code‖reason, CLOSE)` (a second close is a no-op), then wait until `peer_closed` with `closing = true`, so data that arrives meanwhile is dropped. On timeout → `Timeout{Total}`.
- `Drop` / `WsDrop`: if healthy, queue a close 1000, try one non-blocking `flush`, then `kill(Cancelled)` and `multi_remove`. A failed socket still flushes its queued close; `kill` sets `want = 0` so a dead socket is never polled (polling one would spin the reactor).

### 1.9 Network-change detection (no netlink)
`local_address(ip)`: skips empty addresses, `127.*` and `::1`. It takes a FNV-1a hash `| 1` of the address text and swaps it into `LAST[family]` (v4/v6 by presence of `:`). If a previous hash existed and differs → `network::changed()`. The check costs one swap per new connection and never a wakeup. The known cost: a host alternating between two routes (split-tunnel VPN, container bridge) ends its HTTP/3 penalties early, which only loses curl's QUIC head start.

### 1.10 Unsafe invariants (Linux)
- `Easy` and `SList` are `Send` because only one thread uses them at a time: the creator, then the reactor after hand-off.
- `Transfer` is boxed and leaked (`TransferBox(NonNull)`). curl holds the pointer as WRITEDATA, HEADERDATA and PREREQDATA. **Field order matters:** `easy` is the first field, so `curl_easy_cleanup` runs before the slist, body (`POSTFIELDS`) and errbuf it points into are freed.
- `TransferBox::get()` (`&mut`) is legal only outside curl callbacks for that easy. Callbacks create their own `&mut` from userdata. `into_inner()` is legal only after `multi_remove` (no callback can follow).
- `Cmd::Flow` drops its `&mut Transfer` before `curl_easy_pause`, which may re-enter `write_cb`.
- `ErrBuf` is a separate heap block, because curl writes it through a raw pointer outside any Rust borrow of the transfer. It is read only between curl calls.
- `MultiPtr` is `Send`; only `curl_multi_wakeup` uses it cross-thread, under the `wake` mutex. `SendReactor` is `Send`: the multi and share handles are reactor-exclusive after the move.
- Panics never unwind into C: every callback body runs in `rt::os_callback` and returns 0 on panic.
- `curl_multi_info_read`'s message is valid only until the next multi call. It is read immediately (`CURLMsg.data` is a union: `result` is the active member for DONE).

### 1.11 Tests that need no network (Linux)
- Pure gating (`curl_gate` tests run on every host): version table ascending, `http_version` matrix (h3 needs ≥ 7.88, https, HTTP3 feature, `Http1` wins), `lists_protocol`, `sends_empty_body`, `not_in_build`.
- With libcurl present, `transfer()` is built and fed header lines directly with `header(&mut t, line)`, with no socket: `head_blocks` (1xx interim, 3xx without Location or with redirects off is final), `redirect_hops_strip_credentials_off_origin` (same host on another port strips `authorization`/`x-api-key` and keeps others), `redirect_limit_fails_the_head`, `head_is_bounded` (exactly `MAX_HEAD_FIELDS`, and `MAX_HEAD_BYTES / line_len` lines).
- `inbox_keeps_messages_across_cancelled_receives`: the Inbox state machine, tested alone with `Waker::noop`.
- `error_taxonomy`: pure `map_code`.
- `a_failed_multi_ends_the_reactor_not_the_client`: an `Api` with a **fake `curl_multi_poll` returning 4** (`CURLM_INTERNAL_ERROR`) is injected, against a `TcpListener` that accepts and never answers. Asserts `Backend{"libcurl", 4}` and that the next `handle()` has a live reactor. Function-pointer injection is the DST seam used in the original.
- `tests/loopback_policy.rs` (Linux + Windows, std-socket servers): `credentials_stay_on_their_origin`, and `a_stalled_websocket_upgrade_times_out` (accept and never answer; with `connect_timeout(1 s)`, connect_ws fails `Timeout` in under 10 s; `Unsupported` is accepted for curl without ws).

---

## 2. Apple: `NSURLSession` (objc2 / block2)

### 2.1 APIs and versions
- Crates: `objc2`, `objc2-foundation` (`NSURLSession`, `NSURLSessionConfiguration`, `NSMutableURLRequest`, `NSURLSessionDataTask`, `NSURLSessionWebSocketTask`, `NSURLSessionWebSocketMessage`, `NSURLSessionTaskMetrics`, `NSOperationQueue`, `NSHTTPURLResponse`, `NSURLCredential`, ...), and `block2` (`RcBlock`, `StackBlock`).
- On macOS, `Foundation.framework` is `dlopen`ed lazily (`/System/Library/Frameworks/Foundation/Foundation`, via `dlopen2`) on the first session, so an idle CLI linked with `-dead_strip_dylibs` does not map Foundation, CoreFoundation and Swift at start. A failed load panics.
- Platform API floors (Apple availability, not checked in code): WebSocket task macOS 10.15 / iOS 13; `allowsExpensive/ConstrainedNetworkAccess` 10.15 / 13; `assumesHTTP3Capable` macOS 11.3 / iOS 14.5; `NSURLSessionTaskMetrics.networkProtocolName` 10.12 / 10.
- `HttpVersionPref::Http1` → `Unsupported("NSURLSession cannot disable HTTP/2")` at client creation. An `https://` proxy → `Unsupported` at creation (`HTTPSProxy` in the dictionary uses plaintext CONNECT).

### 2.2 Session and delegate
- `PlatformClient { options, session: OnceLock<AppleSession{ session, delegate }> }`. The session is created on first use; `PlatformClient` is `unsafe impl Send + Sync`.
- Configuration (`open_session_inner`):
  - `url_cache` → `defaultSessionConfiguration`. Otherwise `ephemeralSessionConfiguration` + `setURLCache(None)` + `ReloadIgnoringLocalCacheData`.
  - `setHTTPShouldSetCookies(use_cookies)`; `setHTTPMaximumConnectionsPerHost(n)`; `setWaitsForConnectivity`; `setAllowsCellularAccess`; `setAllowsExpensiveNetworkAccess` / `setAllowsConstrainedNetworkAccess` from `network_access()`; iOS only: `multipath_handover` → `MultipathServiceType::Handover`.
  - `setTimeoutIntervalForRequest(idle or UNLIMITED)`, `setTimeoutIntervalForResource(UNLIMITED)`, with `UNLIMITED = u32::MAX as f64` seconds. This replaces NSURLSession's 60 s idle and 7-day resource defaults, so a quiet SSE stream behaves as on WinHTTP and curl. `discretionary` is not used (ignored outside background sessions).
  - Proxy (`apply_proxy`): `System` → untouched; `None` → **an empty dictionary** (disables system proxy lookup); `Custom` → `HTTPEnable`/`HTTPProxy`/`HTTPPort` and `HTTPSEnable`/`HTTPSProxy`/`HTTPSPort` from the proxy URLs, plus `ExceptionsList` (NSArray of bypass strings) → `setConnectionProxyDictionary`.
  - Queue: `NSOperationQueue` with `maxConcurrentOperationCount = 1` (**serial: required for in-order `didReceiveData` per task**), name `net.nsurlsession`, `qualityOfService` from `network_qos`.
  - `sessionWithConfiguration:delegate:delegateQueue:`. The session retains the delegate and queue.
- Delegate class `NetSessionDelegate` (`define_class!`, superclass NSObject), with ivars: `pending: Mutex<HashMap<taskIdentifier, Arc<PendingHttp{ tx, redirects, hop: Mutex<Hop{count, method, uri}> }>>>`, `opening: Mutex<HashMap<taskIdentifier, oneshot::Sender<()>>>`, and `accept_invalid_certs`.

Delegate methods (each wrapped in `autoreleasepool` + `rt::os_callback`):

| Selector | Behaviour |
|---|---|
| `URLSession:didReceiveChallenge:completionHandler:` | if insecure && method == `NSURLAuthenticationMethodServerTrust`: `msg_send![space, serverTrust]` → `[NSURLCredential credentialForTrust:]` → `UseCredential` (msg_send avoids pulling in the Security crate); else `PerformDefaultHandling, nil` |
| `URLSession:dataTask:didReceiveResponse:completionHandler:` | `parse_response` → `tx.respond_with(head, HeadInfo{ url: redirected_url(), decoded: true })` (CFNetwork decodes gzip/deflate/br regardless); always `completion(Allow)` |
| `URLSession:dataTask:didReceiveData:` | empty → ignore. `< COALESCE_MAX` (16 KiB): `enumerateByteRangesUsingBlock` and push each range as a borrowed slice, which avoids `-[NSData bytes]` flattening of discontiguous `_NSDispatchData`. Otherwise push `bytes_from_nsdata(data)` (zero-copy: `Bytes::from_owner(ImmNsData(data.copy()))`) |
| `URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:` | `redirect_request` → completion(new request or nil). nil delivers the 3xx as the response |
| `URLSession:task:didFinishCollectingMetrics:` | runs **before** didComplete: `transactionMetrics.lastObject.networkProtocolName` → `alpn_version` → `tx.set_version` |
| `URLSession:task:didCompleteWithError:` | remove from `pending`: error → `tx.fail(map)`, nil → `tx.close()`. Else remove from `opening`: complete `Err(map or Protocol("websocket closed before the handshake"))` |
| `URLSession:webSocketTask:didOpenWithProtocol:` | remove from `opening` → `Ok(())` |

`alpn_version`: `http/1.0`, `http/1.1`, `h2`; anything starting with `h3` or `quic` → HTTP/3.

### 2.3 Request mapping (`url_request`)
- `NSURL URLWithString` (nil → `Invalid`). The method is set unless GET (static `NSString`s for common verbs).
- `!use_cookies` → `setHTTPShouldHandleCookies(false)`.
- QoS: `Background` → `NetworkServiceTypeBackground`; `UserInitiated|UserInteractive` → `ResponsiveData`; else left at default.
- `req.h3` → `setAssumesHTTP3Capable(true)`; otherwise CFNetwork's own Alt-Svc discovery (the core learns nothing on Apple).
- `setTimeoutInterval(idle or UNLIMITED)`. **Connect timeout is not mapped** (no API).
- Headers: `setValue:forHTTPHeaderField:` replaces, so repeated fields are joined with `", "` (`Cookie` with `"; "`). Non-UTF-8 values → `Invalid` (never dropped).
- Body: `Bytes` → NoCopy `NSData` (`initWithBytesNoCopy:length:deallocator:`, where the deallocator block owns the `Bytes`). NSURLSession copies it on resume.
- `start` runs synchronously under one `autoreleasepool`, because ObjC values are `!Send` and must not live across an `.await`: create the task, build `TaskControl{ task, paused: Mutex<bool> }`, `tx.set_control`, insert into `pending[taskIdentifier]`, `task.resume()`.

### 2.4 Redirects
`redirect_request`: parse the new URL, then `policy::redirect(redirects, hop.count, status, &hop.method, &hop.uri, &to)`:
- `Stop` → nil (deliver the 3xx).
- `TooMany` → `tx.fail(TooManyRedirects)` + `task.cancel()`.
- `Follow{ method, drop_body, strip_credentials }` → `mutableCopy` of the proposed request, set the method, `setHTTPBody(nil)` if `drop_body`, remove `BODY_HEADERS` (if dropping the body) and `CREDENTIAL_HEADERS` (if stripping) with `setValue:nil`, then advance `hop`. Note: only the fixed credential list is stripped here; sensitive-marked custom headers are not, unlike WinHTTP.

### 2.5 Backpressure, cancel, shutdown
- `TaskControl::set_paused(p)`: under the mutex, return if unchanged; else `task.suspend()` or `task.resume()`. These calls are **reference-counted**, so the mutex keeps the suspend count in {0, 1}; overlapping updates could otherwise double-suspend and deadlock a fast stream. Data already requested still arrives after `suspend`.
- `cancel()` → `task.cancel()`, which leads to `didCompleteWithError(-999)` → `Cancelled`. `suspend`, `resume` and `cancel` are callable from any thread.
- Shutdown: `Drop for AppleSession` → `finishTasksAndInvalidate`. Outstanding tasks run on, and the session keeps the delegate until they finish, so bodies and sockets outlive the last client. A completed task releases the delegate's references back to the session. Without this call the session and delegate leak until exit.

### 2.6 Error mapping (`NSURLErrorDomain`)

| Code | `NetError` |
|---|---|
| -1001 timed out | `Timeout{Idle}` (timeoutInterval is an idle timeout) |
| -999 cancelled | `Cancelled` |
| -1007 too many redirects | `TooManyRedirects` |
| -1003 cannot find host, -1006 DNS lookup failed | `Dns(localizedDescription)` |
| -1200..=-1206 (secure connection failed, cert untrusted/expired/...) | `Tls` |
| -1009 not connected, -1004 cannot connect, -1005 connection lost, -1020 data not allowed | `Connect` |
| other | `Backend{"NSURLErrorDomain", code, desc}` |

### 2.7 Response parsing
`downcast_ref::<NSHTTPURLResponse>` (else `Protocol("non-HTTP response")`). `allHeaderFields` is enumerated with a `StackBlock`; only `NSString` values are taken; `try_append_header_bytes` with an overflow flag → `head_too_large()`. Capacity is `min(count, MAX_HEAD_FIELDS)`, because `with_capacity` panics past http's limit. Version is `None` in the head and filled in later by metrics.

### 2.8 WebSocket (`NSURLSessionWebSocketTask`)
- `connect_ws`: synchronously `webSocketTaskWithRequest`, `setMaximumMessageSize(max_ws_message)` (default 1 MiB), insert into `opening`, `resume`, then await the oneshot. Dropping the future drops `PlatformWebSocket`, whose `Drop` calls `task.cancel()`.
- `send`: Text → NoCopy UTF-8 `NSString` (`Utf8Bytes::from_utf8_unchecked`, valid because the core guarantees UTF-8); Binary → NoCopy `NSData`. `sendMessage:completionHandler:` with an `RcBlock` that completes a oneshot. Ping, Pong and Close → `Unsupported("...control frames are handled by the OS")`.
- `recv`: `receiveMessageWithCompletionHandler:` per call (the block is copied by the callee and called at most once). String → `to_bytes` (shared NSData if possible), Data → zero-copy. Unknown type → `Protocol`. **Not cancel-safe in the Linux/Windows sense:** a dropped `recv` future leaves the native receive outstanding, and its message is lost.
- `close(code, reason)`: `cancelWithCloseCode:reason:` returns `Ok(())` at once. It does **not** wait for the peer's close and does not apply `CLOSE_TIMEOUT`. This is a divergence from the other backends.
- Message cap: enforced by the OS (`maximumMessageSize`), not by the core's 1009 logic.

### 2.9 Unsafe invariants (Apple)
- `PlatformClient`, `PlatformWebSocket` and `TaskControl` are `unsafe impl Send/Sync`, because only thread-safe task methods (`suspend`, `resume`, `cancel`, `send`/`receive`, `cancelWithCloseCode`) are called through `&self`, and the delegate's ivars are behind mutexes.
- NoCopy buffers: `nocopy_bytes` hands Foundation `(ptr, len)` from a `Bytes` that the deallocator block owns. `Bytes` never moves its heap data, so the pointer stays valid until Foundation calls the deallocator. An empty buffer returns `None` and an empty object is built instead (the pointer must be non-null).
- `ImmNsData` (`Send + Sync`) wraps a `copy` of an immutable NSData. It is used as the `Bytes` owner and released on drop.
- `NsUtf8::utf8(pool)`: the `&str` must not escape the innermost autorelease pool. Every delegate method opens its own `autoreleasepool`.
- Casts: `allHeaderFields` to `NSDictionary<NSString, AnyObject>` (header keys are NSStrings), and `NSMutableDictionary` to `NSDictionary` (a subclass).
- `msg_send![super(this), init]` on a fresh alloc; `serverTrust` returns +0 `SecTrustRef`; `credentialForTrust:` returns a +0 credential passed straight to the completion handler.

### 2.10 Tests (Apple)
Only `bridge.rs` unit tests (NSString/NSURL round trip, NoCopy UTF-8 NSString) and `tests/apple_smoke.rs` (`#[ignore]`, needs network: example.com GET, httpbin SSE). **No loopback coverage exists**, which is a gap to close: `loopback_policy.rs` is cfg'd to Windows and Linux only.

---

## 3. Windows: WinHTTP (default build)

### 3.1 APIs, DLL loading, versions
- `windows-sys` `Win32_Networking_WinHttp`. `winhttp.dll` is linked with `/DELAYLOAD:winhttp.dll` (the binary's `build.rs`), so it is mapped only on the first WinHTTP call.
- Runtime-resolved exports (`LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` + `GetProcAddress`, cached in a `OnceLock`, the module reference never released). They are resolved by name rather than with `GetModuleHandle` because of delay-loading: an early lookup would cache "absent".
  - `WinHttpQueryHeadersEx`, `WinHttpAddRequestHeadersEx`, `WinHttpReadDataEx` (Server 2022 / Windows 11 era). A static import would stop the binary loading on Windows 10.
  - `iphlpapi!GetNetworkConnectivityHint` (Windows 10 2004+), `iphlpapi!NotifyUnicastIpAddressChange`, `powrprof!PowerRegisterSuspendResumeNotification` (Windows 8+).
- Version-dependent options are best effort (`tune`, error ignored): `RECEIVE_RESPONSE_TIMEOUT` (absent before Windows 10 1903), `IPV6_FAST_FALLBACK`, `TLS_FALSE_START`, `DISABLE_CERT_CHAIN_BUILDING`, `TCP_PRIORITY_HINT`, `HTTP3_HANDSHAKE_TIMEOUT`. HTTP/3 is **probed** at session open: setting `ENABLE_HTTP_PROTOCOL = HTTP2|HTTP3` fails on builds without it.
- WebSocket API (`WinHttpWebSocket*`) requires Windows 8+.

### 3.2 Session (`open_session`, lazy, one per client)
- `WinHttp { session: OnceLock<Arc<Session>>, access, options }`. `WinHttpOpen` is deferred to the first `start` / `connect_ws`. A failure is not cached, and if two first requests race, the winner's session is kept.
- `WinHttpOpen(agent = NULL, access.kind, proxy, bypass, WINHTTP_FLAG_ASYNC)`. There is no agent string because the core sends `User-Agent`.
- Access mode: `None` → `WINHTTP_ACCESS_TYPE_NO_PROXY`; `System` → `AUTOMATIC_PROXY`; `Custom` → `NAMED_PROXY` with a list built by `proxy_list`:
  - http ≠ https → `"http=H;https=S"`; http only, or equal → `"H"` (serves both, so https falls back to http); https only → `"https=S"` (plain http goes direct, as on other OSes).
  - Bypass: `join(";")`.
  - `https://` proxy → `Unsupported("https:// proxies on WinHTTP")`; neither http nor https → `Invalid`.
- Session options:
  - If `Http1` pref: no protocol option. Else `set_option(ENABLE_HTTP_PROTOCOL, H2|H3)` → `h3 = is_ok()`, then `tune(ENABLE_HTTP_PROTOCOL, H2)`. The session mask keeps H2 only; H3 is enabled per request, so a penalized origin stays on TCP even under `Http3`.
  - If h3: `HTTP3_HANDSHAKE_TIMEOUT = quic_handshake_budget(connect) = min(connect/4, 2 s)` ms (session-only option). WinHTTP keeps no memory of a failed QUIC handshake (measured 2.04 s per request against a host with UDP 443 blocked); the core's Alt-Svc penalty bounds the waste to once per penalty.
  - `AUTOLOGON_POLICY`: `Never` → `SECURITY_LEVEL_HIGH`, `Always` → `LOW`, default → `MEDIUM`.
  - `tune_transfers`, which must run **before the first `WinHttpConnect`** (several options fail after it: `DISABLE_GLOBAL_POOLING`, `USE_SESSION_SCH_CRED`, `USE_LOOKASIDE`): `MAX_CONNS_PER_SERVER` and `MAX_CONNS_PER_1_0_SERVER` = n; `IPV6_FAST_FALLBACK=1`; `TLS_FALSE_START=1`; `DISABLE_CERT_CHAIN_BUILDING=1` in insecure test mode only (first request 23→12 ms); Background QoS → `TCP_PRIORITY_HINT = SocketPriorityHintVeryLow (0)` (LEDBAT). **No TCP Fast Open**: measured −37% new-TLS-connection rate, +33% CPU, p99 25 ms vs 5 ms.
  - `ASSURED_NON_BLOCKING_CALLBACKS=1`: WinHTTP runs callbacks inline on its I/O threads. This assumes the caller's wakers do not block (true for `rt`, whose waker is a `SubmitThreadpoolWork`).
- `Session` is kept alive by an `Arc` in every transfer and WebSocket context, so it outlives the client until the last body or socket ends. Connect handles are closed after their request handles (field order).

### 3.3 Network policy at `start`
`check_network(access)`: if anything is denied, one `GetNetworkConnectivityHint` call (~1 µs, no I/O). `expensive = cost ∈ {2 fixed, 3 variable} || roaming`; `constrained = approaching_data_limit || over_data_limit`. A denial → `Connect(reason)`. An unavailable hint counts as "unknown", which is not denied.

### 3.4 Opening a request (`open_request` + `configure`)
- `Origin { secure, host (lowercased), port }` from the URI. `ws`/`wss` fold into `http`/`https`, and default ports are folded in. No host → `Invalid`.
- One UTF-16 buffer holds `host\0path\0`. `WinHttpConnect(session, host, port, 0)` does no I/O; WinHTTP pools connections per session, so a fresh connect handle per request is cheap. `WinHttpOpenRequest(connect, method, path_and_query, NULL, NULL, NULL, secure ? WINHTTP_FLAG_SECURE : 0)`.
- `configure` (each `require` = an error unless it succeeds):

| Policy | Native |
|---|---|
| `req.h3 && session.h3` | `ENABLE_HTTP_PROTOCOL = H2\|H3` on the request |
| `decompress` | `DECOMPRESSION = GZIP\|DEFLATE` (WinHTTP then removes `Content-Encoding` / `Content-Length` itself, so `decoded: false`) |
| redirects follow | `REDIRECT_POLICY = ALWAYS` (https→http followed too, like curl / NSURLSession), `MAX_HTTP_AUTOMATIC_REDIRECTS = max` |
| redirects off | `REDIRECT_POLICY = NEVER` (`max = 0` would fail with `REDIRECT_FAILED`) |
| `!use_cookies` | `DISABLE_FEATURE = WINHTTP_DISABLE_COOKIES` |
| insecure (tests) | `SECURITY_FLAGS = IGNORE_UNKNOWN_CA\|CERT_DATE_INVALID\|CERT_CN_INVALID\|CERT_WRONG_USAGE` |
| timeouts | `WinHttpSetTimeouts(h, resolve = connect, connect = connect, send = idle, receive = idle)` (0 = infinite; a non-zero duration is clamped to ≥ 1 ms), plus `RECEIVE_RESPONSE_TIMEOUT = idle`. `idle: None` disables WinHTTP's default 30 s receive timeout so SSE lives. These native timers are a backstop; precise deadlines are the `rt` timers (3.6) |
| headers | `WinHttpAddRequestHeadersEx(ADD, table of {name,value} narrow pointers into one arena)` (raw bytes); fallback `WinHttpAddRequestHeaders` with a UTF-16 `name: value\r\n` block. Non-ASCII values on the fallback → `Unsupported` (never dropped) |

- Credential stripping on redirect (`Strip`): only when redirects follow. It records a bitmask of the `CREDENTIAL_HEADERS` present and a list of other names whose value is sensitive. Callback flags add `WINHTTP_CALLBACK_FLAG_REDIRECT`. On `REDIRECT`, the target URL (UTF-16, `info_len` units, NUL trimmed) is parsed; if its origin differs (an unparsable URL counts as foreign), each name is removed with `WinHttpAddRequestHeaders("name:", -1, ADDREQ_FLAG_REPLACE)` (`HEADER_NOT_FOUND` is fine). Once stripped they stay stripped, as in fetch. Any other failure fails the request, so a credential is never sent. This exists because WinHTTP rewrites methods like browsers and forwards every caller header across hops.

### 3.5 Transfer state machine (`transfer.rs`)
Callback flags: `SENDREQUEST_COMPLETE, REQUEST_SENT, CONNECTED_TO_SERVER, HEADERS_AVAILABLE, DATA_AVAILABLE, READ_COMPLETE, REQUEST_ERROR, SECURE_FAILURE, HANDLE_CLOSING` (+ `REDIRECT` if following, + `SENDING_REQUEST` for an h3 pilot with a body). Notification flags equal their status values, which is how the half-flags absent from `windows-sys` are expressed.

**Context ownership.** The context is `Arc<Transfer>`, created with `Arc::new_cyclic` so the deadline waker can hold a `Weak`. `set_callback` is installed **before** the context, so a close before the context is set reports context 0, which the callback ignores. `set_context` lends one strong count (`Arc::into_raw` as `usize` in `WINHTTP_OPTION_CONTEXT_VALUE`); if the option fails, the count is reclaimed at once. Every later exit goes through `gate.close()` → `HANDLE_CLOSING` → `reclaim` (`Arc::from_raw`) and drop inside `os_callback`. Every other callback first `borrow`s (`Arc::increment_strong_count` + `from_raw`), so a close issued while handling a callback cannot free the context underneath it. `BodyControl` = `Control(Weak<Transfer>)`, which keeps no cycle. The request body `Bytes` and the read buffer live in the context, so they outlive every in-flight operation. Bodies ≥ 4 GiB → `Invalid`.

**`Gate`** (one `AtomicU32`): bit 31 = `CLOSING`, the low bits count calls in flight. `call(f)` CAS-increments unless closing (returning `None` if closing), runs `f(handle)`, decrements, and the **last caller out after a close request performs `WinHttpCloseHandle`**. `close()` does `fetch_or(CLOSING)` and closes immediately if the state was 0. This guarantees a handle is closed exactly once and never while one of our own calls on it is executing, so a non-callback thread never touches a freed or recycled handle value. Callers must hold an `Arc` to the context, because closing may deliver `HANDLE_CLOSING` synchronously.

**Flags** (`AtomicU8`): `READING 1` (head delivered), `DONE 2` (terminal), `PAUSED 4`, `BUSY 8` (a query/read owns the buffer), `FRESH 16` (`CONNECTED_TO_SERVER` seen, meaning a new connection), `SENT 32` (request head written), `PILOT 64`, `WARM 128` (dial roles, 3.8).

Sequence:
1. `open()` → `send()`: `WinHttpSendRequest(h, NULL, 0, body_ptr, len, len, ctx)` through the gate. An error that is not `ERROR_IO_PENDING` → `fail`. Then `arm_connect()`.
2. `REQUEST_SENT` → `on_sent`: set `SENT` once, `arm_idle()`, `open_dial()`. `SENDREQUEST_COMPLETE` → `on_send_complete`: `on_sent()` (in case REQUEST_SENT was not reported), then `WinHttpReceiveResponse` via the gate.
3. `HEADERS_AVAILABLE` → `on_headers`: drop the resend state. Query `WINHTTP_QUERY_STATUS_CODE|FLAG_NUMBER` (an invalid code → `Protocol`, never a fabricated 500); all headers (3.7); and the version (`HTTP_PROTOCOL_USED`: H3 / H2 flag, else `WINHTTP_QUERY_VERSION` "HTTP/1.0" vs 1.1). `url` = the last `REDIRECT` target. `declared = expected_len(status, headers)` (`UNKNOWN` for HEAD). **If 1 ≤ declared ≤ 8 KiB the head is held** in `held` and delivered together with the body, so the consumer wakes once. Then set `READING` and `pump()`.
4. **Pump** (a trampoline: `pumps` counter; whoever increments from 0 loops while new requests arrived, so completions delivered inline from `WinHttpReadData` never recurse): `issue_read` → `claim()` wins `BUSY` only if `flags & (READING|DONE|PAUSED|BUSY) == READING`, then `arm_idle()`. If it fails because of pause or done with no read in flight, `disarm()` the timer (no network wait is outstanding).
   - `owed = left` (declared bytes still to read); `direct = min(owed, BULK (64 KiB plain / 32 KiB TLS), room)`.
   - If `owed` is known and `direct > least` (`least` = 0 if `WinHttpReadDataEx` exists, else `QUERY_RELEASE` 8 KiB): `read(direct)`. Otherwise `query()`: `WinHttpQueryDataAvailable` → `DATA_AVAILABLE(n)` → `n == 0` means finished, else `read(read_len(n, room))`, where `read_len = max(1, min(arrived, room))`.
   - `read(len)`: `prepare` a fresh `BytesMut::with_capacity(len)` and pass its spare capacity to `WinHttpReadDataEx(h, buf, len, NULL, 0, 0, NULL)` (completes with what has arrived) or `WinHttpReadData` (waits to fill). **A filling read is never asked for more than has arrived or is owed**, so it never waits on a quiet stream.
   - `READ_COMPLETE(n)`: `n == 0` → finish. Else `take(n)` (`set_len(n)`; if n ≥ 16 KiB and under half the capacity, copy instead of pinning a large block), decrement `left`, `release()` the held head, `push(chunk)`. If `owed == 0` → finish (no query round trip to learn the end). Else `free()` BUSY and `pump()`.
   - Rationale (measured): bulk direct reads cut 4 MB CPU by ~2.7x. TLS loses a quarter of throughput at 64 KiB because WinHTTP stops decrypting ahead. Plaintext WinHTTP releases about 8 KiB per query, and a filling read larger than what arrived lags NDJSON lines by 250–440 ms, so undeclared bodies keep the query path.
5. **Backpressure:** `set_paused(true)` → set `PAUSED` (the in-flight read completes; the next `claim` fails and disarms the idle timer). `set_paused(false)` → clear and `pump()`. Each read is sized to `room`, so at most one read overshoots.
6. **Cancel:** `Control::cancel` → `fail(Cancelled)`. `fail` is `mark_done` (one winner; disarms the timer), then `release` the held head (the error belongs to the body), `end_dial`, `tx.fail`, `gate.close()`. Closing the request handle cancels any in-flight operation, and `HANDLE_CLOSING` frees the context. `finish` is the same with `tx.close()`.
7. **Errors:** `SECURE_FAILURE` → `fail(secure_failure(flags))`. `REQUEST_ERROR` → `WINHTTP_ASYNC_RESULT { dwResult: API_*, dwError }` → `on_error(api, code)`, where:
   - **Resend rule** (`policy::resend(reused, lost)` = Chromium's `ShouldResendRequest`): `reused = !FRESH`; `lost` = code ∈ {`CONNECTION_ERROR`, `INVALID_SERVER_RESPONSE`, `OPERATION_CANCELLED`} (OPERATION_CANCELLED is WinHTTP aborting requests queued on a dying connection; our own cancel marks DONE first, so it never resends). If both hold and resend state remains (cleared on the first response byte, head or redirect; at most `MAX_RESENDS` = 50 attempts), the transfer is marked done **quietly**, its gate closed, and `open(... attempt+1, role)` is called with the same `ChunkSender`. Trade-off accepted, as in Chromium: a server that read the whole request and then dropped the connection without answering gets it twice.
   - Otherwise `map_error`. A `Timeout{Connect}` on a connection that is up (`WINHTTP_OPTION_CONNECTION_INFO` succeeds, and for https `SECURITY_FLAGS & SECURITY_FLAG_SECURE`) is a stalled upload → `Timeout{Idle}`.
8. A panic in a callback (`os_callback` → `None`) → `fail(Io("WinHTTP callback panicked"))`, also contained.

### 3.6 Deadlines owned by the transfer (`Deadline`)
WinHTTP's own timers are unreliable, for two reasons:
- **Coarse tick:** any receive timeout up to 4 s fires after 4 s, and 5 s fires after 8 s (measured on loopback).
- **The §5 bug:** a request sent onto a kept-alive connection as the server closes it sometimes gets **no callback at all** (measured 1 in 1,500–4,000 such races on build 26340; no notification for 90 s whatever the timeouts; reproduced in `bench/whrepro` with plain `windows-sys`). Only disabling keep-alive avoided it. `WINHTTP_OPTION_FAILED_CONNECTION_RETRIES` cut ordinary stale-connection errors from ~4,500 to 1 per 12,000 but did not prevent the lost callbacks (a possible follow-up).

So the transfer holds one `rt::Sleep` in `Mutex<Option<(Sleep, phase)>>` with a waker `DeadlineWake(Weak<Transfer>)`, so the timer never keeps the transfer alive:
- **Connect phase** (phase 0): armed when `WinHttpSendRequest` returns (unless the head was already written inline on a reused connection). It covers resolve, proxy, TCP, TLS and waiting for a free connection, everything until `REQUEST_SENT`. Expiry → `Timeout{Connect}`, **never resent** (the server may have the request).
- **Idle phase** (`SENT`): armed at `REQUEST_SENT`, pushed back by each issued read (`Sleep::reset`, a plain store; the timer re-checks when its old deadline passes), dropped while the consumer holds the body paused and at the end. The request body counts as one write, because WinHTTP reports no upload progress.
- `arm(phase, after)` ignores stale phases (`flags & SENT != phase`) and finished transfers. A budget that has already passed (the poll is `Ready` at once) fails immediately, since nothing would ever wake it. `on_deadline` re-polls the sleep and fails with the phase it was **armed for**.

### 3.7 Header and version queries
- `WinHttpQueryHeadersEx(h, WINHTTP_QUERY_EX_ALL_HEADERS | WINHTTP_QUERY_FLAG_WIRE_ENCODING, 0, CP_UTF8, NULL, NULL, buf, &len, &headers, &count)` into a 4 KiB pointer-aligned stack scratch, growing to the heap on `ERROR_INSUFFICIENT_BUFFER`. Wire encoding gives narrow strings with the exact bytes received. Any other failure falls back to the classic path, since some builds export the function but lack `EX_ALL_HEADERS`.
- Classic fallback: `WINHTTP_QUERY_RAW_HEADERS_CRLF` size probe (must fail with `INSUFFICIENT_BUFFER`; any other failure is the request's error, never an empty head), then UTF-16 → lossy String, skip the status line, `append_header_line` per line.
- `HeaderMap::try_with_capacity(min(count, MAX_HEAD_FIELDS))`.

### 3.8 HTTP/3 dial coalescing (`dial.rs`)
Problem: WinHTTP multiplexes HTTP/3 only onto an existing connection; 64 concurrent first requests open 45–64 QUIC connections (`MAX_CONNS_PER_SERVER`, `DISABLE_STREAM_QUEUE` and `FIRST_AVAILABLE_CONNECTION` change nothing). Fix: per session, `Dials { Mutex<Vec<(u64 origin_key, State)>> }` with `State = Dialing(Vec<Arc<Transfer>>) | Warm | Serial`. At most `KNOWN_MAX` = 16 non-dialing origins are remembered (the oldest is evicted).
- `origin_key`: FNV-1a over the lowercased host and the port's LE bytes, **https only** (`None` otherwise, so cleartext never shares a pilot). A collision only shares a gate.
- `enter`: no entry → push `Dialing([])` → `Pilot` (send now). Dialing → append → `Held` (opened, handle and callback and context set, but **not sent**). Warm → `Warm`. Serial → `Free`.
- The pilot's head written (`REQUEST_SENT`, or `SENDING_REQUEST` if it has a body, since its REQUEST_SENT waits for the response) → `open_dial`: read `HTTP_PROTOCOL_USED`, `claim_pilot` (one-shot bit), `opened(origin, protocol)` → H3 → `Warm`, 0 (HTTP/1.x) → `Serial`, TCP h2 → forgotten (cold). Then each waiter: if QUIC, mark it `WARM`; else set its `ENABLE_HTTP_PROTOCOL = H2` and clear `h3` on its resend copy. Then `t.send()` (the waiter's connect deadline starts here).
- A `Warm` request that sees `CONNECTED_TO_SERVER` → `cooled(origin)` (the pooled connection is gone).
- A pilot that ended before `SENT` → `end_dial(err)` → `ended()`: if the error is shared (anything except `Cancelled` / `Invalid`) or there are no waiters, all waiters fail with it (they would hit the same origin). Otherwise the first waiter becomes the next pilot (looping if it has ended meanwhile).
- A held request that ends → `withdraw` (dropped outside the lock; its last `Arc` may be this one), so a stalled pilot keeps no cancelled request alive.
- HTTP/2 is deliberately **not** gated: WinHTTP serves 64 streams on one h2 connection slower than 64 connections (35k vs 21k ops/s), because it serializes request heads per connection (p50 664 µs wait at 64-way).
- Measured: a cold 64-way start opens 1 connection instead of 64, +14–29% req/s, the same cycles/op. Code cost about 4.6 KB.

### 3.9 Error mapping (`ffi::map_error(api, code)`)

| Code (`ERROR_WINHTTP_*`) | `NetError` |
|---|---|
| `TIMEOUT` (12002) | `Timeout{ api == "WinHttpSendRequest" ? Connect : Idle }`, then possibly re-mapped to Idle (3.5 step 7) |
| `OPERATION_CANCELLED` (12017) | `Cancelled` |
| `NAME_NOT_RESOLVED` | `Dns` |
| `CANNOT_CONNECT`, `CONNECTION_ERROR` | `Connect` |
| `SECURE_FAILURE[_PROXY]`, `SECURE_CHANNEL_ERROR`, `SECURE_INVALID_CA/CERT`, `SECURE_CERT_CN_INVALID/DATE_INVALID/REVOKED/REV_FAILED/WRONG_USAGE` | `Tls` |
| `CLIENT_AUTH_CERT_NEEDED[_PROXY]` | `Tls("server requires a client certificate")` |
| `INVALID_URL`, `UNRECOGNIZED_SCHEME` | `Invalid` |
| `REDIRECT_FAILED` | `TooManyRedirects` |
| `INVALID_SERVER_RESPONSE`, `HEADER_SIZE_OVERFLOW`, `HEADER_COUNT_EXCEEDED`, `CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW`, `RESPONSE_DRAIN_OVERFLOW` | `Protocol` |
| other in 12000..=12200 | `Backend{"WinHTTP", code, api}` |
| anything else | `Io(os code)` |

`SECURE_FAILURE` callback flags → a joined reason list: `CERT_REV_FAILED` "revocation check failed", `INVALID_CERT`, `CERT_REVOKED`, `INVALID_CA` "untrusted certificate authority", `CERT_CN_INVALID` "certificate name mismatch", `CERT_DATE_INVALID`, `CERT_WRONG_USAGE`, `SECURITY_CHANNEL_ERROR`; with no known bit, `"secure failure (flags 0x..)"`. Sync failures use `GetLastError()` on the calling thread right after the call. `ffi::pending(ok)` treats `FALSE + ERROR_IO_PENDING` as success.

### 3.10 WebSocket (`ws.rs`, no worker thread)
- Upgrade: method forced to `GET`, `h3 = decompress = false`. `open_request`, then `WinHttpSetOption(WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, NULL, 0)` (required), then `tune(ENABLE_HTTP_PROTOCOL, 0)` to keep the upgrade off HTTP/2 (WinHTTP has no RFC 8441). Callback flags: `SENDREQUEST_COMPLETE, HEADERS_AVAILABLE, READ_COMPLETE, WRITE_COMPLETE, REQUEST_ERROR, SECURE_FAILURE, CLOSE_COMPLETE, SHUTDOWN_COMPLETE, HANDLE_CLOSING` (+ `REDIRECT` with Strip).
- `WsShared` holds `upgrade: Gate`, `socket: OnceLock<Gate>`, `max_message`, `_session: (connect, Arc<Session>)`, `strip`, `connect_tx`, `aborted`, `dropped`, `recv_pumps`, and `state: Mutex<WsState>`. It is **lent once per handle** (upgrade request, socket), and each lend is reclaimed by that handle's `HANDLE_CLOSING`.
- `WinHttpSendRequest` (no body) → `SENDREQUEST_COMPLETE` → `WinHttpReceiveResponse` → `HEADERS_AVAILABLE` → status must be 101, else `Protocol("websocket upgrade expected 101, got N")` → `WinHttpWebSocketCompleteUpgrade(h, 0)` → set callback, then context (second lend) on the still-private socket → publish into `socket` (`OnceLock`) → `SeqCst` fence → close the upgrade handle (as Microsoft's sample does) → if `aborted`, close the socket; else `connect_tx Ok`.
- The handshake runs entirely under `rt::timeout(connect)`. With `idle: None`, WinHTTP's receive timeout is off, and the keep-alive drop bug can also strike here. `AbortOnDrop` guard: set `aborted` (SeqCst), fence, close the upgrade, and close the socket if it is published. The fence pairs with the publish, so a published socket is always closed.
- **Send lane** (one op at a time: `SendOp = Idle | Data | Close | Shutdown`): `poll_start_send` registers on `send_waiters` while busy. Errors come first; after `local_closed` (or `peer_closed` for data) → `closed()`. The payload is **moved** into `send_buf` (cloning a Vec-backed `Bytes` allocates) and kept until `WRITE_COMPLETE` / `SHUTDOWN_COMPLETE`. Data → `WinHttpWebSocketSend(h, UTF8|BINARY_MESSAGE_BUFFER_TYPE, p, n)`; Close/Shutdown → `WinHttpWebSocketShutdown(h, code, p, n)` (it may overlap the receive lane). **A data send resolves as soon as WinHTTP accepts the frame**; a later write failure surfaces on the next op. `close()` **never calls `WinHttpWebSocketClose`**, which must not overlap a send or receive.
- Ping/Pong → `Unsupported("WinHTTP sends ping / pong frames itself")` (it answers pings and sends keepalives). Close via `send` → `Invalid`. Payload ≥ 4 GiB → `Invalid`.
- **Receive lane** (one receive in flight, trampolined `pump_recv`): wanted if `closing || (ready.is_empty() && (waiters || partial))`, and not busy, errored, peer-closed, locally closed (unless closing) or dropped. The message accumulates in `rx: BytesMut`. Each receive reserves `min(RECV_BLOCK = 16 KiB, room)` with `room = max_message - len + 1` (one byte past the cap, so an oversize message is detected before the buffer grows further), and lends `read_len(spare, room)` bytes of spare capacity to `WinHttpWebSocketReceive(h, buf, len, NULL, NULL)`. Completion `READ_COMPLETE` with `WINHTTP_WEB_SOCKET_STATUS { dwBytesTransferred, eBufferType }` (read unaligned):
  - `len > max_message` → clear, `error = BodyLimit`, then `too_big()`: if the send lane is free, `Shutdown(1009)`, else close the socket.
  - While `closing`: data is discarded.
  - `*_FRAGMENT_BUFFER_TYPE` → `partial = Some(is_text)` and continue. `*_MESSAGE_BUFFER_TYPE` → complete. If `len < max(COPY_MAX 4 KiB, capacity/8)`, copy out and reuse the block; else take the block zero-copy. `ws::received` validates.
  - `CLOSE_BUFFER_TYPE` → `on_peer_close`: `WinHttpWebSocketQueryCloseStatus(h, &code, reason[123], 123, &len)`. Code 1005 (`EMPTY_CLOSE_STATUS`) → `Close(None)`; else `close_status(code, reason)`. Pushed as the last message.
  - `READ_COMPLETE` with null info → `recv_failed` (the lane would otherwise stay busy forever).
- `REQUEST_ERROR` on the socket → `WINHTTP_WEB_SOCKET_ASYNC_RESULT { Operation, AsyncResult.dwError }`: the receive op → `recv_failed`; otherwise set the error, wake receivers, `send_finished(Err)`. On the upgrade handle → `fail_upgrade(async_error)`.
- `close(code, reason)` within `CLOSE_TIMEOUT`: take the send slot as `Close`, await `SHUTDOWN_COMPLETE`, then await `peer_closed` on `close_waiters` (pumping receives). On timeout, close the socket → `Timeout{Total}`.
- **Drop:** `dropped = true`, wake receivers, `teardown()`. If a send is in flight, its completion calls teardown again. If healthy and not locally closed → `Shutdown(1001 going away)` and do not wait. Else `socket.close()`.
- `Registration` guards remove their slot from the waiter list on drop, so cancelled `recv`/`close` futures neither keep a receive wanted nor get woken.

### 3.11 Network-change watch (`watch_network`)
`Once`: `NotifyUnicastIpAddressChange(AF_UNSPEC, cb, NULL, initial=0, &h)`, where `MIB_ADD_INSTANCE (1)` / `MIB_DELETE_INSTANCE (2)` → `network::changed()`; plus `PowerRegisterSuspendResumeNotification(DEVICE_NOTIFY_CALLBACK=2, &static {cb, 0}, &h)`, where `PBT_APMRESUMEAUTOMATIC (0x12)` → changed. Both run on OS threads, only on events, and are never unregistered. Registration happens on the first HTTP/3 penalty (or the first Winsock pooled connection).

### 3.12 System proxy resolver (`proxy.rs` + `vecmap.rs`; Winsock build only)
The default WinHTTP build lets WinHTTP resolve proxies itself (`AUTOMATIC_PROXY`). `proxy.rs` exists only so the Winsock stack can use the OS resolver. Keep it in mind if the new design ever routes its own sockets:
- Per-origin cache `VecMap<Origin, Slot{ Ready{route, until} | Pending{id, waiters} }>`. Each origin is resolved once with `WinHttpCreateProxyResolver` + `WinHttpGetProxyForUrlEx(resolver, "scheme://host:port/", &WINHTTP_AUTOPROXY_OPTIONS{ ALLOW_STATIC|ALLOW_AUTOCONFIG|ALLOW_CM [+AUTO_DETECT with DHCP|DNS_A] [+CONFIG_URL pac], fAutoLogonIfChallenged=1 }, ctx)` (async and out of process). On `GETPROXYFORURL_COMPLETE`: `WinHttpGetProxyResult` → entries → hops (`fProxy == 0` → Direct; HTTP/HTTPS scheme → `"scheme://host:port"`; SOCKS is skipped) → `WinHttpFreeProxyResult`.
- User settings come from `WinHttpGetIEProxyConfigForCurrentUser` (strings freed with `GlobalFree`).
- TTLs: `ROUTE_TTL` 5 min; a failed resolution goes direct for `FAILED_TTL` 30 s (as WinHTTP does). Proxies that refused a connection are skipped for `BAD_PROXY_FOR` 5 min (at most `MAX_BAD` = 16). At most `MAX_ORIGINS` = 64 slots and in-flight resolutions; beyond that, requests queue. Cancelled queued requests are dropped rather than resolved. Slot ids prevent a stale completion or failure report from evicting a newer route.
- Plain-`http` requests under PAC/WPAD resolve their **full URL uncached** (the script may route by path); https reaches PAC as an origin only (as in Chromium).
- `VecMap`: two parallel `Vec`s with a linear scan and swap-remove (no hashing; 16 KB less code than hashbrown).

### 3.13 Unsafe invariants (Windows)
- `Handle` is `Send + Sync` because WinHTTP handles may be used and closed from any thread. Declaration order: `request` before `connect` in `Opened`; `(connect, Arc<Session>)` in contexts, dropped after the request handle is gone (the child closes before the parent).
- Context lend/borrow/reclaim (3.5): exactly one `reclaim` per `lend`, in `HANDLE_CLOSING` (or immediately if `set_context` failed). `HANDLE_CLOSING` is the last notification for a handle. Context 0 is always ignored.
- `ReadBuf(UnsafeCell<BytesMut>)` is `unsafe impl Sync`. It is touched only through a `Claim`, and at most one claim exists per transfer. The hand-offs are ordered by WinHTTP's operation completion (lend → completion) and by `BUSY` Release/Acquire (free → next claim). `Claim::resume` is `unsafe`: it is valid only for `DATA_AVAILABLE` / `READ_COMPLETE`, each of which completes exactly one operation issued through `lend`. Issuing a read without a claim does not compile.
- WinHTTP writes into the `BytesMut` spare capacity; `set_len(n)` is legal only up to the bytes WinHTTP reported (clamped to capacity / `rx_lent`). The WS `rx` spare capacity is never reallocated while `recv_busy`.
- All OS payloads (`WINHTTP_ASYNC_RESULT`, `WINHTTP_WEB_SOCKET_STATUS`, `WINHTTP_WEB_SOCKET_ASYNC_RESULT`, DWORDs) are read with `read_unaligned`.
- `transmute::<FARPROC, Option<fn>>` for runtime exports relies on the documented signatures (`winhttp.h`, `netioapi.h`, `powerbase.h`).
- `WinHttpSetStatusCallback` returns `WINHTTP_INVALID_STATUS_CALLBACK` (`-1` as a pointer) on failure, which is checked as `usize::MAX`.
- Static assertion: `PlatformClient` and `PlatformWebSocket` are `Send + Sync`.

### 3.14 Tests (Windows, `windows/tests.rs` ~1.9k lines)
Infrastructure that needs no network and is worth reusing:
- `block_on`: a minimal executor that polls only when woken and **fails if there is no wake for 120 s** ("a lost wakeup?"). A retry loop would hide lost wakeups.
- `LIVE_TRANSFERS` / `LIVE_WS` counters (incremented when a context is created, decremented in its `Drop`, under `cfg(test)`) and `wait_zero` prove every context is reclaimed. `serial()` mutex for tests that share counters.
- `loopback_server(serve)`: a std `TcpListener` with one thread per connection, a `Wire` reader (`head()`, `body(&head)`, `line`, `field`), `script_server(&[Step::Write | Sleep(ms) | Hold])` with `Seen { requests, closed_after_ms }`, `closing_server(Close::Stale(ms) | AfterSecond | MidUpload)`, `ws_echo_server(close_reply)` plus `accept_ws` / `ws_accept` (checked against the RFC 6455 example), and a canned gzip response `GZIP_HELLO`.

Loopback tests (default run): decoded headers describe the delivered bytes; truncated body → error; declared body read in bulk with a slow consumer; total deadline cancels without polling; quiet SSE event delivered immediately; NDJSON trickle delivered per line; native redirect reports the effective URL; stalled upload → `Idle`; WS echo; WS close overlapping a pending receive; WS message cap + cancelled waiters; data after a peer close refused; `idle_timeout_is_precise` (on time, not on the 4 s tick); `resend_only_after_a_stale_keepalive` (40 sequential + 10 bursts of 4 against a server closing 5 ms after each answer; each answered request processed exactly once; a fresh connection cut mid-upload not resent; a reused one dropped after the full read **is** resent, giving the server log `["POST /a","POST /b","POST /b"]`; tolerates rare `Timeout{Connect}` losses, ≥ 38/40); `connect_deadline_until_the_head_is_written` (TLS to a silent server → Connect); `deadlines_at_the_edges_still_fire` (zero budget, a never-answered 101); dial tests: `concurrent_first_requests_share_one_dial` (8 admitted in one poll pass, the server holds connections until released; at most 2 accepts), `cancelled_pilot_ends_its_dial`, `cancelled_waiters_leave_a_stalled_dial`. Pure tests: `error_mapping`, `gate_defers_close_until_last_call` (a real sync `WinHttpOpen` handle; close inside a call is deferred; idempotent), `named_proxy_list_matches_for_target`, `data_cost_policy`, `origin_folds_ws_and_defaults`, dial `keys_are_https_origins`.
- Ignored: `live_*` (real network: GET/HEAD/POST, gzip, timeouts, a 35 s quiet stream, redirects, cancel frees the transfer, backpressure, WS echo, Alt-Svc → h3), and `stale_keepalive_race_is_bounded` (8 threads × 1,500 requests; prints how many ended `Timeout{Connect}`).
- Repro outside the crate: `bench/whrepro` (`cargo run --release -- 8 1500`).

---

## 4. Windows `native/` (Winsock transport): not to be ported

The new implementation uses WinHTTP only. This section records what the
`winsock-transport` feature contained and why it existed, so the trade-off is on file.

| File (lines) | Implements |
|---|---|
| `mod.rs` (1.4k) | the stack entry: h1/h2/ws over non-blocking Winsock, h3 over own QUIC, SChannel TLS, SSPI auth; WinHTTP only for system proxies |
| `tcp.rs` (0.7k) | `GetAddrInfoExW` async DNS, Happy Eyeballs (RFC 8305, 250 ms stagger, 100 ms floor after a failure: §9), `TCP_NODELAY`, on `rt`'s reactor (`ProcessSocketNotifications`) |
| `tls.rs` (0.9k) | TLS 1.2/1.3 over SChannel (`InitializeSecurityContextW`, SNI, ALPN via `SECBUFFER_APPLICATION_PROTOCOLS`, `SCH_CREDENTIALS`), certificate validation like WinHTTP's |
| `stream.rs` (0.4k) | plain/TLS byte stream with one in-place plaintext buffer (zero-copy body splits) |
| `h1.rs` (0.8k) | RFC 9112 framing as pure functions (Content-Length, chunked, read-until-close) |
| `h2.rs` (2.3k), `hpack.rs` (0.75k) | RFC 9113 driver-task-per-connection; HPACK full decoder + stateless encoder |
| `ws.rs` (1.1k) | RFC 6455 client (BCrypt SHA-1 accept check, OS-RNG masks) |
| `inflate.rs` (0.8k) | gzip/zlib/raw deflate streaming via `miniz_oxide`, stops at high water |
| `pool.rs` (0.7k), `route.rs` (0.3k), `auth.rs` (0.4k) | per-origin pool (LIFO h1 idle, one shared h2, per-host lease cap), direct/proxy routing with CONNECT tunnels, Negotiate/NTLM via SSPI (401/407) |
| `quic/` (`conn` 3.2k, `h3` 1.7k, `tls` 0.6k, `crypto` 0.5k, `frame`, `packet`, `params`, `qpack`, `hystart`, `udp`) | sans-IO QUIC v1 client (loss recovery, PTO, NewReno + HyStart++, flow control, Retry, key update, DPLPMTUD 1452), SChannel QUIC-mode TLS, BCrypt AES-GCM/ECB, QPACK with capacity 0, HTTP/3 |
| `loopback.rs`, `loopback/auth.rs` | loopback tests incl. proxies and an SSPI acceptor |

Why it existed (DECISIONS §3, §7):
- **Cost:** WinHTTP is markedly heavier. At 64-way: 42k req/s, 211 µs CPU/req, 63 MB vs Winsock 62k, 78 µs, 13 MB. Sequential: 89 vs 22 µs CPU/req. Cold start ~53 vs ~22 ms. Idle 3.3 vs 1.8 MB and 366 vs 163 handles. WinHTTP's HTTP/3 rides msquic.sys: 540k vs 90k cycles/op at 64-way plus ~150k/op in the System process, and handshake p50 8.3 vs 2.4 ms. No public msquic.dll ships with Windows (shipping one adds 631 KB, 36 threads, 17.8 MB).
- **Costs of keeping it:** ~20k lines of protocol and crypto code (tests included) to own and harden (fuzz and Kani proofs were added), +~390 KB binary (Winsock 912 KB vs 525 KB default), and gates still open: Kerberos on a real domain, per-URL PAC against real WPAD, real-cert h2 runs. Two behaviour divergences: §8 (a close-delimited HTTPS body without `close_notify` fails strictly on Winsock, while WinHTTP is believed lenient), and §9 (RFC 8305 pacing).
- **Decision recorded for the rewrite:** use the OS-provided stack (WinHTTP) and accept its CPU, memory and h3 overhead in exchange for zero protocol code. The bugs to work around are kept in view: §5 lost callbacks (connect deadline until head written), coarse timers (own idle timer), h3 cold-start fan-out (dial gate), h2 head serialization (do not gate h2). WinHTTP's h3 is worse than its h2 nearly everywhere (uploads ~5 MB/s, 2x handshake latency), so the default build should not prefer or race h3 (H3_RESULTS "HTTP/2 vs HTTP/3 by stack").

---

## 5. Android (out of scope for now)

`HttpEngine` (the platform-bundled Cronet; availability is checked at run time) is reached through JNI and a DEX-embedded Java shim (`Shim.java`, `dex.rs`). `UrlRequest` callbacks drive the `ChunkSender`. Pause is applied asynchronously on a control thread, and redirects go through `onRedirectReceived` + `policy::redirect`. It falls back to `HttpURLConnection` on a worker pool when the API is missing or the proxy is `None`/`Custom` (uses `java.net.Proxy`; `https://` → `Unsupported`). The JavaVM comes from `JNI_OnLoad`, `register_runtime` or `JNI_GetCreatedJavaVMs` (API 31+), and the context from `ActivityThread.currentApplication()`; without them, client creation fails `Unsupported`. QoS maps to `setPriority` plus worker thread priority, and cost policy to `ConnectivityManager`. WebSockets return `Unsupported` (no OS client). `HttpEngine` always decodes bodies; `HttpURLConnection` strips its own encoding headers (`decoded: false`).

---

## 6. Behaviour matrix (quick diff of the three in-scope backends)

| Aspect | Linux curl | Apple | WinHTTP |
|---|---|---|---|
| who follows redirects | core (a new easy per hop) | OS + delegate decides | OS + `REDIRECT` callback strips |
| strips sensitive-marked custom headers | yes (policy `apply`) | **no** (fixed list only) | yes (`marked`) |
| connect timeout | native | **none** | own timer until head written |
| idle timeout precision | 1 s granularity (`LOW_SPEED_TIME`) | NSURLSession's | own timer (precise) |
| pause mechanism | `CURL_WRITEFUNC_PAUSE` / `curl_easy_pause(CONT)` | `suspend`/`resume` (refcounted; mutex-serialized) | stop issuing reads (`PAUSED` flag) |
| overshoot past 256 KiB | ≤ 1 callback | data already requested | ≤ 1 read (sized to room) |
| head size bound | 256 KiB + 1024 fields | 1024 fields | 1024 fields (+ WinHTTP's own) |
| resend on stale keep-alive | curl's internal | CFNetwork's | own rule, ≤ 50 |
| WS ping/pong send | allowed (`CURLWS_PING/PONG`) | `Unsupported` | `Unsupported` |
| WS close waits for peer | yes (10 s) | **no** (cancelWithCloseCode) | yes (10 s) |
| WS recv cancel-safe | yes (Inbox) | **no** | yes (waiters + ready queue) |
| WS max message | core, 1009 close | OS `maximumMessageSize` | core, 1009 Shutdown |
| `Http1` pref | `HTTP_VERSION_1_1` | `Unsupported` | no protocol flags |
| negotiated version known | at head | after body (metrics) | at head |

---

## 7. Known bugs, workarounds, TODOs

- **WinHTTP §5 lost callback** on a closing keep-alive connection (build 26340; 1 in 1.5k–4k races; 0 in 48k on a later rerun). Workaround: the connect deadline until `REQUEST_SENT`, so the request ends `Timeout{Connect}`, not resent. Recheck with `bench/whrepro` and the `stale_keepalive_race_is_bounded` test on newer builds. Possible follow-up: `FAILED_CONNECTION_RETRIES`.
- **WinHTTP coarse timer tick** (4 s granularity): own `rt` idle timer.
- **WinHTTP h3 cold fan-out**: dial gate. A pilot failure is not remembered; the next cold request dials again.
- **WinHTTP h2 serializes request heads** per connection: do not coalesce h2.
- WinHTTP reports no upload progress, so a steady upload longer than `idle` fails `Idle` (the same as WinHTTP's own timeouts).
- `WinHttpReadData` (pre-Server 2022) waits to fill its buffer: direct reads only for more than 8 KiB owed.
- WinHTTP memory under 64-way bursts is OS segment-heap growth that decommits about 0.5–0.75 s later (settled 9.6 / 17.4 MB TLS). The legacy NT heap manifest trade-off is documented in `harness.manifest`. Per-process options tried and rejected: `USE_SESSION_SCH_CRED`, `DISABLE_GLOBAL_POOLING`, `HTTP2_RECEIVE_WINDOW`, `USE_LOOKASIDE`, `WORKER_THREAD_COUNT`, `HeapOptimizeResources`. Querying raw option id 187 crashes the process; id 132 = 0 forces HTTP/1.1.
- WinHTTP's first request in a process: `ProxyDetection` takes 0.8–4.7 ms even with no proxy.
- curl: `curl_global_init` is not thread-safe below 7.84 against other in-process initialisers (accepted). curl < 8.3 has no head bound (own 256 KiB). Builds from 7.86 to 8.10 export ws stubs (checked via the protocols list). 7.87's `HTTP_VERSION_3` is h3-only (never used). Network-change detection is heuristic (local address).
- curl idle timeout granularity is whole seconds (`div_ceil`).
- Apple gaps: no connect timeout; WS `close` does not wait for the peer close; WS `recv` is not cancel-safe; sensitive-marked custom headers are not stripped on cross-origin redirects; no loopback tests; `Http1` unsupported; `https://` proxies unsupported; a failed Foundation `dlopen` panics.
- Apple WebSocket max message is the OS's (no 1009 from the core).
- DECISIONS §6 Chromium-derived TODOs: PAC per-URL granularity and proxy-config invalidation, SSE/read-buffer retention, bounding connection counts, h2 credit recovery.

---

## 8. Seams the rewrite must keep (for sans-IO / DST / fuzz / proofs)

- **Pure decision functions** already factored out and testable on every host: `curl_gate::{http_version, lists_protocol, sends_empty_body, not_in_build, refusal}`, `map_code`, `ffi::map_error`, `secure_failure_flags`, `proxy_list`, `cost` / `NetworkAccess::deny`, `dial::{origin_key, Dials}`, `policy::{redirect, next_hop, resend}`, `read_len`, `quic_handshake_budget`, `Strip::on_redirect` (minus the FFI call). These are the natural Kani/proptest targets. For example, `Gate`'s state word (CAS count + CLOSING bit) is a small model-checkable protocol: closed exactly once, never during a call. Dials can be checked for "no held transfer is stranded"; Intake for "paused ⇒ eventually resumed or cancelled".
- **State machines that should become sans-IO cores**, each with OS events as input and OS calls as output: the curl transfer (header lines, write chunks, Flow, Cancel, Done), the curl `Inbox`, the WinHTTP transfer flags/claim/deadline machine (status callbacks + timer → issue send/receive/query/read/close), the WinHTTP WS lanes, and the Apple `TaskControl` suspend-count machine.
- **Injection points used today:** a function-pointer table (`Api` with a fake `curl_multi_poll`), `ChunkSender`/`BodyStream::pair()` driven with `Waker::noop`, feeding `header()` directly, and loopback std-socket servers with scripted steps. A DST harness would replace the `rt` timer (deadlines), the OS callback thread (ordering and reentrancy, including inline completion from `WinHttpReadData`), and `HANDLE_CLOSING` timing.
- **Invariants worth asserting in simulation:** every lend reclaimed exactly once (the `LIVE_*` counters); no callback after `multi_remove` or `HANDLE_CLOSING`; head delivered before any body byte; `fail`/`finish` win at most once; the body's buffered bytes stay ≤ HIGH_WATER + one read/callback; a cancelled consumer never causes a resend; a connect timeout is never resent; credentials are never sent off-origin after a redirect.
