//! `WinHTTP` backend tests. `live_*` tests hit the real network
//! (`cargo test -p net -- --ignored live_`); they share the live-context
//! counters, so they run one at a time.

use std::future::{Future, poll_fn};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_core::Stream;

use super::{LIVE_TRANSFERS, LIVE_WS, Origin};
use crate::{
    Client, HttpVersionPref, NetError, Redirects, Request, RequestOptions, TimeoutPhase, Version,
    WsMessage,
};

#[test]
fn origin_folds_ws_and_defaults() {
    let o = |s: &str| Origin::of(&s.parse().expect("uri"));
    assert_eq!(o("wss://A.example/x"), o("https://a.example:443/"));
    assert_eq!(o("ws://a.example"), o("http://a.example:80"));
    assert_ne!(o("https://a.example"), o("http://a.example"));
    assert_ne!(o("https://a.example"), o("https://b.example"));
    let v6 = o("http://[::1]:8080/").expect("origin");
    assert_eq!((v6.host.as_str(), v6.port), ("::1", 8080));
}

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::util::lock(&SERIAL)
}

/// Minimal executor (no runtime): poll only when woken. A lost wakeup in
/// the backend is never hidden by a retry: with no wake for
/// [`NO_WAKE_FOR`] the test fails, naming it, instead of hanging.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread, std::sync::atomic::AtomicBool);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.1.store(true, Ordering::SeqCst);
            self.0.unpark();
        }
    }
    let unpark = Arc::new(Unpark(std::thread::current(), false.into()));
    let waker = Waker::from(Arc::clone(&unpark));
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        let deadline = Instant::now() + NO_WAKE_FOR;
        while !unpark.1.swap(false, Ordering::SeqCst) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "no wake for {NO_WAKE_FOR:?}: a lost wakeup?"
            );
            std::thread::park_timeout(left);
        }
    }
}

/// Longer than any deadline a test waits out.
const NO_WAKE_FOR: Duration = Duration::from_secs(120);

async fn next(body: &mut crate::BodyStream) -> Option<Result<Bytes, NetError>> {
    poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)).await
}

fn wait_zero(counter: &AtomicUsize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while counter.load(Ordering::SeqCst) != 0 {
        assert!(
            Instant::now() < deadline,
            "{what} still alive: {}",
            counter.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Builder for live tests (they run on the stack the build selects).
fn builder() -> crate::ClientOptions {
    Client::builder()
}

fn client() -> Client {
    builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

async fn text(r: crate::Response) -> String {
    String::from_utf8_lossy(&r.bytes().await.expect("body")).into_owned()
}

#[test]
#[ignore = "network"]
fn live_get_head_post() {
    let _g = serial();
    let c = client();
    let t0 = Instant::now();
    block_on(async {
        let r = c
            .send(Request::get("https://example.com/"))
            .await
            .expect("GET");
        eprintln!("[{:?}] GET {} {:?}", t0.elapsed(), r.status, r.version());
        assert!(r.status.is_success(), "{}", r.status);
        assert!(r.headers.contains_key("content-type"));
        assert!(text(r).await.contains("Example Domain"));

        let r = c
            .send(Request::new(crate::Method::HEAD, "https://example.com/"))
            .await
            .expect("HEAD");
        assert!(r.status.is_success());
        assert!(r.bytes().await.expect("body").is_empty());

        let r = c
            .send(
                Request::post("https://httpbin.org/post")
                    .header("content-type", "application/json")
                    .expect("valid header")
                    .body(r#"{"hello":"winhttp"}"#),
            )
            .await
            .expect("POST");
        assert!(r.status.is_success());
        assert!(text(r).await.contains("winhttp"));

        // Non-ASCII (UTF-8) header bytes are sent; the core's User-Agent is used.
        let mut req = Request::get("https://httpbin.org/headers");
        req.headers.insert(
            "x-net-test",
            crate::HeaderValue::from_bytes("caf\u{e9}".as_bytes()).expect("value"),
        );
        let body = text(c.send(req).await.expect("headers")).await;
        eprintln!("httpbin /headers: {}", body.replace('\n', " "));
        assert!(body.contains("X-Net-Test"), "{body}");
        assert!(body.contains(crate::DEFAULT_USER_AGENT), "{body}");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
#[ignore = "network"]
fn live_gzip_is_decoded_and_headers_normalized() {
    let _g = serial();
    block_on(async {
        let r = client()
            .send(Request::get("https://httpbin.org/gzip"))
            .await
            .expect("gzip");
        assert!(
            !r.headers.contains_key("content-encoding"),
            "{:?}",
            r.headers
        );
        assert!(!r.headers.contains_key("content-length"), "{:?}", r.headers);
        assert!(text(r).await.contains("\"gzipped\": true"));
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
#[ignore = "network"]
fn live_total_timeout() {
    let _g = serial();
    let req = Request::get("https://httpbin.org/delay/10")
        .options(RequestOptions::new().timeout(Duration::from_secs(2)));
    let start = Instant::now();
    let r = block_on(client().send(req));
    eprintln!(
        "delay/10 with 2 s total: {:?} after {:?}",
        r.as_ref().map(|r| r.status),
        start.elapsed()
    );
    assert!(
        matches!(
            r,
            Err(NetError::Timeout {
                phase: TimeoutPhase::Total
            })
        ),
        "{r:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(4));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
#[ignore = "network"]
fn live_idle_timeout() {
    let _g = serial();
    let c = builder()
        .idle_timeout(Duration::from_secs(2))
        .build()
        .expect("client");
    let start = Instant::now();
    let r = block_on(c.send(Request::get("https://httpbin.org/delay/10")));
    eprintln!(
        "delay/10 with 2 s idle: {:?} after {:?}",
        r.as_ref().map(|r| r.status),
        start.elapsed()
    );
    assert!(
        matches!(
            r,
            Err(NetError::Timeout {
                phase: TimeoutPhase::Idle
            })
        ),
        "{r:?}"
    );
    // 2 s after the request is sent (plus connect + TLS), not WinHTTP's 4 s tick.
    assert!(start.elapsed() < Duration::from_millis(3_500));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// No idle timeout set: a stream quiet for longer than `WinHTTP`'s default
/// 30 s receive timeout must stay alive (SSE-style). Public endpoints cap
/// their delays at 10 s, so a loopback server goes quiet for 35 s instead.
#[test]
#[ignore = "slow (35 s)"]
fn live_quiet_stream_outlives_default_receive_timeout() {
    static QUIET: &[Step] = &[
        Step::Write(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 2\r\n\r\na",
        ),
        Step::Sleep(35_000),
        Step::Write(b"b"),
    ];
    let _g = serial();
    let (port, _) = script_server(QUIET);
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .build()
        .expect("client");
    let start = Instant::now();
    let body = block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/events")))
            .await
            .expect("head");
        text(r).await
    });
    eprintln!("quiet stream: {body:?} after {:?}", start.elapsed());
    assert_eq!(body, "ab");
    assert!(
        start.elapsed() > Duration::from_secs(34),
        "{:?}",
        start.elapsed()
    );
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
#[ignore = "network"]
fn live_redirect_policy() {
    let _g = serial();
    let c = client();
    block_on(async {
        let r = c
            .send(Request::get("https://httpbin.org/redirect/3"))
            .await
            .expect("follow");
        assert_eq!(r.status, 200);

        let max1 = RequestOptions::new().redirects(Redirects { max: 1 });
        let r = c
            .send(Request::get("https://httpbin.org/redirect/3").options(max1))
            .await;
        assert!(matches!(r, Err(NetError::TooManyRedirects)), "{r:?}");

        let none = RequestOptions::new().redirects(Redirects::NONE);
        let r = c
            .send(Request::get("https://httpbin.org/redirect/3").options(none))
            .await
            .expect("3xx");
        assert_eq!(r.status, 302);
        assert!(r.headers.contains_key("location"));

        // 303 POST → GET without the body; 307 keeps both.
        for (code, method, data) in [(303, "GET", ""), (307, "POST", "hello")] {
            let url = format!("https://httpbin.org/redirect-to?url=%2Fanything&status_code={code}");
            let body = text(
                c.send(Request::post(url).body("hello"))
                    .await
                    .expect("redirected"),
            )
            .await;
            assert!(
                body.contains(&format!("\"method\": \"{method}\"")),
                "{code}: {body}"
            );
            assert!(
                body.contains(&format!("\"data\": \"{data}\"")),
                "{code}: {body}"
            );
        }

        // Credentials survive same-origin hops and are dropped cross-origin.
        let same = Request::get("https://httpbin.org/redirect-to?url=%2Fheaders")
            .header("authorization", "Bearer s3cret")
            .expect("valid header");
        assert!(
            text(c.send(same).await.expect("same origin"))
                .await
                .contains("s3cret")
        );
        let cross = Request::get(
            "https://httpbin.org/redirect-to?url=https%3A%2F%2Fwww.httpbin.org%2Fheaders",
        )
        .header("authorization", "Bearer s3cret")
        .expect("valid header")
        .header("cookie", "c=1")
        .expect("valid header")
        .header("x-keep", "yes")
        .expect("valid header");
        let body = text(c.send(cross).await.expect("cross origin")).await;
        eprintln!("cross-origin echo: {}", body.replace('\n', " "));
        assert!(!body.contains("s3cret") && !body.contains("c=1"), "{body}");
        assert!(body.contains("X-Keep"), "{body}");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// `Auto`: first contact over TCP (h2), HTTP/3 after the `Alt-Svc` advert;
/// an origin without HTTP/3 never pays a QUIC attempt.
#[test]
#[ignore = "network"]
fn live_http3_after_alt_svc() {
    let _g = serial();
    let c = builder()
        .http_version(HttpVersionPref::Auto)
        .build()
        .expect("client");
    block_on(async {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            let r = c
                .send(Request::get("https://cloudflare-quic.com/"))
                .await
                .expect("h3 host");
            let (version, alt) = (r.version(), r.headers.get("alt-svc").cloned());
            drop(r.bytes().await);
            eprintln!(
                "cloudflare-quic.com: {version:?} in {:?} (alt-svc {alt:?})",
                t.elapsed()
            );
            seen.push(version);
        }
        assert_eq!(
            seen[0],
            Some(Version::HTTP_2),
            "first contact over TCP: {seen:?}"
        );
        assert_eq!(seen.last(), Some(&Some(Version::HTTP_3)), "{seen:?}");
        for _ in 0..2 {
            let t = Instant::now();
            let r = c
                .send(Request::new(crate::Method::HEAD, "https://httpbin.org/get"))
                .await
                .expect("no-h3 host");
            eprintln!("httpbin.org: {:?} in {:?}", r.version(), t.elapsed());
            assert!(t.elapsed() < Duration::from_secs(3), "no QUIC stall");
            assert_ne!(r.version(), Some(Version::HTTP_3));
        }
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

const BIG: &str = "https://speed.cloudflare.com/__down?bytes=10000000";

#[test]
#[ignore = "network"]
fn live_streaming_cancel_frees_transfer() {
    let _g = serial();
    let c = client();
    block_on(async {
        // 1. Drop mid-body.
        let r = c.send(Request::get(BIG)).await.expect("big");
        let mut body = r.body;
        let mut got = 0usize;
        while got < 1_000_000 {
            got += next(&mut body).await.expect("chunk").expect("ok").len();
        }
        drop(body);
        wait_zero(&LIVE_TRANSFERS, "transfer after body drop");

        // 2. Drop a response that was never read (backend paused at high water).
        let r = c.send(Request::get(BIG)).await.expect("big");
        std::thread::sleep(Duration::from_millis(500));
        drop(r);
        wait_zero(&LIVE_TRANSFERS, "transfer after paused response drop");

        // 3. Drop the send future before headers arrive.
        {
            let mut fut = pin!(c.send(Request::get(BIG)));
            let _ = poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
        }
        wait_zero(&LIVE_TRANSFERS, "transfer after send-future drop");
    });
}

#[test]
#[ignore = "network"]
fn live_backpressure_full_download() {
    let _g = serial();
    let c = builder().build().expect("client");
    let start = Instant::now();
    let total = block_on(async {
        let r = c.send(Request::get(BIG)).await.expect("big");
        eprintln!("10 MB: {} {:?}", r.status, r.version());
        let mut body = r.body;
        let (mut total, mut chunks) = (0usize, 0usize);
        while let Some(chunk) = next(&mut body).await {
            total += chunk.expect("chunk").len();
            chunks += 1;
            if chunks % 64 == 0 {
                // Slow consumer: forces pause / resume cycles.
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        total
    });
    eprintln!(
        "10 MB with 64 KiB high-water: {total} bytes in {:?}",
        start.elapsed()
    );
    assert_eq!(total, 10_000_000);
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
#[ignore = "network"]
fn live_websocket_echo() {
    let _g = serial();
    let c = client();
    block_on(async {
        let ws = c
            .connect_ws(Request::get("wss://echo.websocket.org/"))
            .await
            .expect("connect");
        // Client speaks first: must not wait for any inbound message.
        ws.send(WsMessage::text("hello-1")).await.expect("send");
        assert!(matches!(
            ws.send(WsMessage::Ping(Bytes::new())).await,
            Err(NetError::Unsupported(_))
        ));

        // A receive in flight must not block a concurrent send.
        let echoed = |want: &'static str| {
            let ws = &ws;
            async move {
                loop {
                    match ws.recv().await.expect("recv") {
                        WsMessage::Text(t) if t == want.as_bytes() => return,
                        other => eprintln!("ws skip: {other:?}"),
                    }
                }
            }
        };
        {
            let mut recv = pin!(echoed("hello-2"));
            assert!(poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx).is_pending())).await);
            ws.send(WsMessage::text("hello-2")).await.expect("send");
            recv.await;
        }

        // 100 KiB binary → arrives in several receive fragments.
        let big = Bytes::from((0..100 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        ws.send(WsMessage::Binary(big.clone())).await.expect("send");
        loop {
            match ws.recv().await.expect("recv") {
                WsMessage::Binary(b) => {
                    assert_eq!(b, big);
                    break;
                }
                other => eprintln!("ws skip: {other:?}"),
            }
        }

        ws.close(1000, "bye").await.expect("close");
        eprintln!("recv after close: {:?}", ws.recv().await);
        drop(ws);
        wait_zero(&LIVE_WS, "websocket after close");

        // Drop with a receive pending and no close handshake.
        let ws = c
            .connect_ws(Request::get("https://echo.websocket.org/"))
            .await
            .expect("connect");
        {
            let mut r = pin!(ws.recv());
            // The native transport may already hold the server's greeting.
            if poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx).is_pending())).await {
                std::thread::sleep(Duration::from_millis(300));
                let _ = poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx))).await;
            }
        }
        drop(ws);
        wait_zero(&LIVE_WS, "websocket after drop with pending recv");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

// —— loopback WebSocket ————————————————————————————————————————————————————

/// `Sec-WebSocket-Accept` for `key`: base64(SHA-1(key ‖ GUID)) through
/// `BCryptHash` / `CryptBinaryToStringA`.
fn ws_accept(key: &str) -> String {
    use windows_sys::Win32::Security::Cryptography as cr;
    let input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let mut digest = [0u8; 20];
    // SAFETY: SHA-1 pseudo-handle; buffers valid for their lengths.
    let st = unsafe {
        cr::BCryptHash(
            cr::BCRYPT_SHA1_ALG_HANDLE,
            std::ptr::null(),
            0,
            input.as_ptr(),
            input.len() as u32,
            digest.as_mut_ptr(),
            20,
        )
    };
    assert_eq!(st, 0, "BCryptHash");
    let mut out = [0u8; 32];
    let mut len = out.len() as u32;
    let flags = cr::CRYPT_STRING_BASE64 | cr::CRYPT_STRING_NOCRLF;
    // SAFETY: `out` holds `len` bytes; 20 bytes encode to 28 + NUL.
    let ok = unsafe {
        cr::CryptBinaryToStringA(digest.as_ptr(), 20, flags, out.as_mut_ptr(), &raw mut len)
    };
    assert_ne!(ok, 0, "CryptBinaryToStringA");
    String::from_utf8_lossy(&out[..len as usize]).into_owned()
}

#[test]
fn ws_accept_rfc_example() {
    assert_eq!(
        ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}

/// A listener on a free loopback port, and the port.
pub(super) fn listen() -> (std::net::TcpListener, u16) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    (listener, port)
}

/// Loopback server: every connection runs `serve` on its own thread.
pub(super) fn loopback_server(serve: impl Fn(Wire) + Clone + Send + 'static) -> u16 {
    let (listener, port) = listen();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let serve = serve.clone();
            std::thread::spawn(move || serve(Wire::new(conn)));
        }
    });
    port
}

/// The server side of one test connection, the one HTTP/1.1 request reader
/// of every loopback server: bytes read past a request head stay buffered
/// for the next read, so a head, its body and whatever follows (the next
/// request, WebSocket frames) can be read in any mix.
pub(super) struct Wire {
    conn: TcpStream,
    buf: Vec<u8>,
}

/// One request head as a test server read it (the text through the blank line).
pub(super) struct Head(String);

impl std::ops::Deref for Head {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Head {
    /// The request line.
    #[cfg(feature = "winsock-transport")]
    pub(super) fn line(&self) -> &str {
        self.0.split("\r\n").next().unwrap_or_default()
    }

    /// A field's value (`name` in any case).
    pub(super) fn field(&self, name: &str) -> Option<&str> {
        self.0.split("\r\n").skip(1).find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    /// The declared `Content-Length` (0 without one).
    pub(super) fn len(&self) -> usize {
        self.field("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
}

impl Wire {
    pub(super) fn new(conn: TcpStream) -> Self {
        Self {
            conn,
            buf: Vec::new(),
        }
    }

    /// Buffer more bytes; `false` once the peer is gone.
    fn fill(&mut self) -> bool {
        let mut chunk = [0u8; 4096];
        match self.conn.read(&mut chunk) {
            Ok(0) | Err(_) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
        }
    }

    /// The next request head (`None` if the peer went away first).
    pub(super) fn head(&mut self) -> Option<Head> {
        let end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if !self.fill() {
                return None;
            }
        };
        let text = String::from_utf8_lossy(&self.buf[..end]).into_owned();
        self.buf.drain(..end);
        Some(Head(text))
    }

    /// The `Content-Length` body of `head` (`None` if it was cut short).
    pub(super) fn body(&mut self, head: &Head) -> Option<Vec<u8>> {
        let len = head.len();
        while self.buf.len() < len {
            if !self.fill() {
                return None;
            }
        }
        Some(self.buf.drain(..len).collect())
    }

    /// The socket, for its options.
    #[cfg(feature = "winsock-transport")]
    pub(super) fn stream(&self) -> &TcpStream {
        &self.conn
    }

    /// A request and its body. One that expects `100 Continue` gets it
    /// first, unless `decline` says to answer without the body (`None` body:
    /// it was never sent).
    #[cfg(feature = "winsock-transport")]
    pub(super) fn request(
        &mut self,
        decline: impl Fn(&Head) -> bool,
    ) -> Option<(Head, Option<Vec<u8>>)> {
        let head = self.head()?;
        if head.field("expect") == Some("100-continue") {
            if decline(&head) {
                return Some((head, None));
            }
            self.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").ok()?;
        }
        let body = self.body(&head)?;
        Some((head, Some(body)))
    }
}

impl Read for Wire {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.buf.is_empty() {
            return self.conn.read(out);
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}

impl Write for Wire {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.conn.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.conn.flush()
    }
}

/// Read a WebSocket upgrade request from `conn` and accept it (`101`);
/// nothing after the request head is consumed.
pub(super) fn accept_ws(conn: &mut Wire) {
    let head = conn.head().expect("upgrade");
    let accept = ws_accept(head.field("sec-websocket-key").expect("key"));
    write!(
        conn,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .expect("101");
}

#[derive(Clone, Copy)]
enum WsCloseReply {
    Echo,
    #[cfg(feature = "winsock-transport")]
    Withhold,
}

/// Loopback echo server: frames echoed as received (opcode and FIN kept,
/// so fragments come back as fragments). The server can also withhold its
/// close reply until the client disconnects.
fn ws_echo_server(close_reply: WsCloseReply) -> u16 {
    loopback_server(move |mut conn| {
        accept_ws(&mut conn);
        loop {
            let mut hdr = [0u8; 2];
            if conn.read_exact(&mut hdr).is_err() {
                return;
            }
            let mut len = u64::from(hdr[1] & 0x7f);
            if len == 126 {
                let mut b = [0u8; 2];
                conn.read_exact(&mut b).expect("len16");
                len = u64::from(u16::from_be_bytes(b));
            } else if len == 127 {
                let mut b = [0u8; 8];
                conn.read_exact(&mut b).expect("len64");
                len = u64::from_be_bytes(b);
            }
            let mut mask = [0u8; 4];
            conn.read_exact(&mut mask).expect("mask");
            let mut payload = vec![0u8; usize::try_from(len).expect("len")];
            conn.read_exact(&mut payload).expect("payload");
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            if hdr[0] & 0x0f == 8 && !matches!(close_reply, WsCloseReply::Echo) {
                let _ = conn.read(&mut [0]);
                return;
            }
            let mut frame = vec![hdr[0]];
            match payload.len() {
                n @ 0..126 => frame.push(n as u8),
                n @ 126..65536 => {
                    frame.push(126);
                    frame.extend_from_slice(&(n as u16).to_be_bytes());
                }
                n => {
                    frame.push(127);
                    frame.extend_from_slice(&(n as u64).to_be_bytes());
                }
            }
            frame.extend_from_slice(&payload);
            conn.write_all(&frame).expect("echo");
            if hdr[0] & 0x0f == 8 {
                return;
            }
        }
    })
}
#[test]
fn loopback_websocket_echo() {
    let _g = serial();
    let port = ws_echo_server(WsCloseReply::Echo);
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    block_on(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("connect");
        ws.send(WsMessage::text("hi")).await.expect("send");
        assert_eq!(ws.recv().await.expect("recv"), WsMessage::text("hi"));
        // Sends resolve on issue: a burst queues on the one write slot.
        for i in 0..5000u32 {
            ws.send(WsMessage::binary(i.to_be_bytes().to_vec()))
                .await
                .expect("burst send");
        }
        // Held while later ones land behind them in the same buffer.
        let mut held = Vec::new();
        for _ in 0..5000u32 {
            held.push(ws.recv().await.expect("burst recv"));
        }
        for (i, got) in (0..5000u32).zip(held) {
            assert_eq!(got, WsMessage::binary(i.to_be_bytes().to_vec()));
        }
        // Larger than the first receive buffer: reassembled from fragments.
        let big = Bytes::from((0..300_000u32).map(|i| i as u8).collect::<Vec<_>>());
        ws.send(WsMessage::Binary(big.clone()))
            .await
            .expect("big send");
        assert_eq!(ws.recv().await.expect("big recv"), WsMessage::Binary(big));
        // Small again after bulk: the buffer shrinks back, data stays right.
        ws.send(WsMessage::text("after")).await.expect("send");
        assert_eq!(ws.recv().await.expect("recv"), WsMessage::text("after"));
        ws.close(1000, "bye").await.expect("close");
        assert_eq!(
            ws.recv().await.expect("close frame"),
            WsMessage::Close(Some((1000, "bye".into())))
        );
        assert!(ws.recv().await.is_err(), "recv after close");
        assert!(
            ws.send(WsMessage::text("late")).await.is_err(),
            "send after close"
        );
    });
    wait_zero(&LIVE_WS, "websocket after close");
}

#[cfg(feature = "winsock-transport")]
#[test]
fn loopback_winsock_websocket_close_timeout() {
    // Its socket lives the whole close budget: no other test may count
    // live sockets meanwhile.
    let _g = serial();
    let port = ws_echo_server(WsCloseReply::Withhold);
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .build()
        .expect("client");
    block_on(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("connect");
        let start = Instant::now();
        let result = rt::timeout(Duration::from_secs(15), ws.close(1000, ""))
            .await
            .expect("Winsock close deadline");
        let err = NetError::timeout(TimeoutPhase::Total);
        assert_eq!(result, Err(err.clone()));
        assert_eq!(ws.recv().await, Err(err));
        eprintln!("close timed out after {:?}", start.elapsed());
    });
}

// —— loopback HTTP/1.x fixtures ——————————————————————————————————————————————

/// One step of a scripted response.
#[derive(Clone, Copy)]
enum Step {
    Write(&'static [u8]),
    Sleep(u64),
    /// Keep the connection until the client closes it (recorded in
    /// [`Seen::closed_after_ms`]).
    Hold,
}

/// What a [`script_server`] saw.
#[derive(Default)]
struct Seen {
    /// Requests whose head was read.
    requests: AtomicUsize,
    /// Per connection: ms from accept until the client closed (EOF / reset).
    closed_after_ms: Mutex<Vec<u128>>,
}

/// Loopback server: each connection reads one request head, plays
/// `script`, then closes (unless the script holds it).
fn script_server(script: &'static [Step]) -> (u16, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let s = Arc::clone(&seen);
    let port = loopback_server(move |mut conn| {
        let t0 = Instant::now();
        if conn.head().is_none() {
            return;
        }
        s.requests.fetch_add(1, Ordering::SeqCst);
        for step in script {
            match *step {
                Step::Write(b) => {
                    if conn.write_all(b).is_err() {
                        break;
                    }
                }
                Step::Sleep(ms) => std::thread::sleep(Duration::from_millis(ms)),
                Step::Hold => {
                    let mut sink = [0u8; 256];
                    while conn.read(&mut sink).is_ok_and(|n| n > 0) {}
                    crate::util::lock(&s.closed_after_ms).push(t0.elapsed().as_millis());
                }
            }
        }
    });
    (port, seen)
}
fn loopback() -> Client {
    builder()
        .proxy(crate::ProxyOptions::None)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

async fn drain(body: &mut crate::BodyStream) -> (usize, Option<NetError>) {
    let mut n = 0;
    while let Some(chunk) = next(body).await {
        match chunk {
            Ok(b) => n += b.len(),
            Err(e) => return (n, Some(e)),
        }
    }
    (n, None)
}

/// `gzip` of `hello` (one stored deflate block).
const GZIP_HELLO: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 28\r\nConnection: close\r\n\r\n\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff\x01\x05\x00\xfa\xffhello\x86\xa6\x10\x36\x05\x00\x00\x00";

#[test]
fn loopback_decoded_headers_describe_delivered_bytes() {
    static GZ: &[Step] = &[Step::Write(GZIP_HELLO)];
    // An encoding WinHTTP does not decode stays labelled, with its length.
    static BR: &[Step] = &[Step::Write(
        b"HTTP/1.0 200 OK\r\nContent-Encoding: br\r\nContent-Length: 3\r\n\r\nabc",
    )];
    let _g = serial();
    let (port, _) = script_server(GZ);
    let c = loopback();
    block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/gz")))
            .await
            .expect("gzip");
        eprintln!("gzip headers: {:?}", r.headers);
        assert!(
            !r.headers.contains_key("content-encoding"),
            "{:?}",
            r.headers
        );
        assert!(!r.headers.contains_key("content-length"), "{:?}", r.headers);
        assert_eq!(text(r).await, "hello");
    });
    let (port, _) = script_server(BR);
    block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/br")))
            .await
            .expect("br");
        eprintln!("br: {:?} {:?}", r.version(), r.headers);
        assert_eq!(r.version(), Some(Version::HTTP_10));
        assert_eq!(
            r.headers
                .get("content-encoding")
                .map(crate::HeaderValue::as_bytes),
            Some(&b"br"[..])
        );
        assert_eq!(
            r.headers
                .get("content-length")
                .map(crate::HeaderValue::as_bytes),
            Some(&b"3"[..])
        );
        assert_eq!(text(r).await, "abc");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
fn loopback_truncated_body_is_an_error() {
    static SHORT: &[Step] = &[Step::Write(
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nab",
    )];
    static CHUNKED: &[Step] = &[Step::Write(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n",
    )];
    // HEAD carries no body whatever Content-Length says.
    static HEAD: &[Step] = &[
        // Large enough for a direct read of the "owed" bytes: none come.
        Step::Write(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n"),
        Step::Hold,
    ];
    let _g = serial();
    let c = loopback();
    for (what, script) in [("content-length", SHORT), ("chunked", CHUNKED)] {
        let (port, _) = script_server(script);
        let (n, err) = block_on(async {
            let mut r = c
                .send(Request::get(format!("http://127.0.0.1:{port}/")))
                .await
                .expect("head");
            drain(&mut r.body).await
        });
        eprintln!("{what}: {n} bytes, {err:?}");
        assert!(n <= 2, "{what}");
        assert!(err.is_some(), "{what}: premature close must fail the body");
    }
    let (port, _) = script_server(HEAD);
    block_on(async {
        let mut r = c
            .send(Request::new(
                crate::Method::HEAD,
                format!("http://127.0.0.1:{port}/"),
            ))
            .await
            .expect("head");
        assert_eq!(drain(&mut r.body).await, (0, None));
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// A declared body is read directly in bulk ([`super::transfer`]): every byte
/// arrives, in order, while a slow consumer keeps the room small; a body cut
/// short of its declared length fails instead of hanging.
#[test]
fn loopback_declared_body_reads_in_bulk() {
    const LEN: usize = 2 << 20;
    let pattern = |i: usize| (i % 251) as u8;
    let _g = serial();
    let c = loopback();
    let port = loopback_server(move |mut conn| {
        while let Some(head) = conn.head() {
            let (len, send) = if head.contains("/short") {
                (1 << 20, 300_000)
            } else {
                (LEN, LEN)
            };
            let body: Vec<u8> = (0..send).map(pattern).collect();
            let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n");
            let _ = conn.write_all(&body);
            if send < len {
                return;
            }
        }
    });
    block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/full")))
            .await
            .expect("head");
        let mut body = r.body;
        let mut at = 0;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.expect("chunk");
            let in_order = chunk.iter().enumerate().all(|(i, &b)| b == pattern(at + i));
            assert!(in_order, "byte order at {at}");
            at += chunk.len();
            rt::sleep(Duration::from_micros(200)).await;
        }
        assert_eq!(at, LEN, "whole declared body");

        let mut r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/short")))
            .await
            .expect("head");
        let (n, err) = drain(&mut r.body).await;
        assert!(n <= 300_000, "only what was sent: {n}");
        assert!(err.is_some(), "a body short of its declared length fails");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
fn loopback_total_deadline_cancels_without_polling() {
    static STALL: &[Step] = &[
        Step::Write(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nab"),
        Step::Hold,
    ];
    let _g = serial();
    let (port, seen) = script_server(STALL);
    let c = loopback();
    let r = block_on(
        c.send(
            Request::get(format!("http://127.0.0.1:{port}/"))
                .options(RequestOptions::new().timeout(Duration::from_millis(500))),
        ),
    )
    .expect("head");
    // Nobody polls the body: the deadline alone must cancel the transfer.
    let t0 = Instant::now();
    while crate::util::lock(&seen.closed_after_ms).is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(5), "transfer still open");
        std::thread::sleep(Duration::from_millis(10));
    }
    let closed = crate::util::lock(&seen.closed_after_ms)[0];
    eprintln!("closed after {closed} ms");
    assert!(closed < 2_000, "{closed} ms");
    // Whatever was queued (at most the two bytes that arrived), then the
    // timeout.
    let mut body = r.body;
    let (n, err) = block_on(drain(&mut body));
    eprintln!("after the deadline: {n} bytes, {err:?}");
    assert!(n <= 2);
    assert_eq!(err, Some(NetError::timeout(TimeoutPhase::Total)));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
fn loopback_quiet_sse_event_is_delivered_immediately() {
    static SSE: &[Step] = &[
        Step::Write(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n9\r\ndata: x\n\n\r\n",
        ),
        Step::Sleep(1_500),
        Step::Write(b"0\r\n\r\n"),
    ];
    let _g = serial();
    let (port, _) = script_server(SSE);
    let c = loopback();
    let t0 = Instant::now();
    let first = block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/sse")))
            .await
            .expect("head");
        let mut events = r.events();
        let ev = poll_fn(|cx| Pin::new(&mut events).poll_next(cx)).await;
        let at = t0.elapsed();
        assert_eq!(
            ev.expect("event").expect("ok").data_str().expect("utf8"),
            "x"
        );
        at
    });
    eprintln!("first SSE event after {first:?}");
    assert!(first < Duration::from_millis(1_000), "{first:?}");
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// Every body is read as it arrives, whatever its content type: an NDJSON
/// line the server flushed reaches the consumer before the next one exists.
#[test]
fn loopback_ndjson_trickle_is_delivered_per_line() {
    static NDJSON: &[Step] = &[
        Step::Write(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"i\":1}\n\r\n",
        ),
        Step::Sleep(1_500),
        Step::Write(b"8\r\n{\"i\":2}\n\r\n0\r\n\r\n"),
    ];
    let _g = serial();
    let (port, _) = script_server(NDJSON);
    let c = loopback();
    let t0 = Instant::now();
    let (first, at, rest) = block_on(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/stream")))
            .await
            .expect("head");
        let mut body = r.body;
        let first = next(&mut body).await.expect("chunk").expect("ok");
        let at = t0.elapsed();
        (first, at, drain(&mut body).await)
    });
    eprintln!("first NDJSON line after {at:?}");
    assert_eq!(&first[..], b"{\"i\":1}\n");
    assert!(at < Duration::from_millis(1_000), "{at:?}");
    assert_eq!(rest, (8, None));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// The head reports where `WinHTTP`'s own redirects ended (Alt-Svc is
/// learned against that origin).
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn native_redirect_reports_effective_url() {
    use crate::reactor::BodyStream;
    static OK: &[Step] = &[Step::Write(
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
    )];
    let _g = serial();
    let (b, _) = script_server(OK);
    let redirect: &'static [u8] = format!(
        "HTTP/1.1 301 Moved\r\nLocation: http://127.0.0.1:{b}/final\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes()
    .leak();
    let script: &'static [Step] = vec![Step::Write(redirect)].leak();
    let (a, _) = script_server(script);
    let c = loopback();
    let session = c.inner.backend.session().expect("session");
    let prepared = c
        .prepare(
            Request::get(format!("http://127.0.0.1:{a}/")),
            crate::Kind::Http,
        )
        .expect("prepared");
    let (tx, mut body) = BodyStream::pair();
    super::transfer::start(session, &c.inner.options, prepared, tx).expect("start");
    let head = block_on(poll_fn(|cx| body.poll_head(cx))).expect("head");
    assert_eq!(head.status, 200);
    assert_eq!(
        body.take_url().map(|u| u.to_string()),
        Some(format!("http://127.0.0.1:{b}/final"))
    );
    drop(body);
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// The per-request HTTP/3 options are accepted where the build has HTTP/3
/// (probed once per session; without it the request stays on TCP).
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn h3_request_options_apply() {
    let c = loopback();
    let session = c.inner.backend.session().expect("session");
    let mut prepared = c
        .prepare(Request::get("https://127.0.0.1:1/"), crate::Kind::Http)
        .expect("prepared");
    prepared.h3 = true;
    eprintln!("winhttp HTTP/3: {}", session.h3);
    super::open_request(session, &prepared, &c.inner.options).expect("h3 request options");
}

/// A server that stops reading a large upload: the send stalls on an
/// established connection, which is an idle timeout, not a connect one.
#[test]
fn stalled_upload_times_out_as_idle() {
    static STALL: &[Step] = &[Step::Sleep(10_000)];
    let _g = serial();
    let (port, _) = script_server(STALL);
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .idle_timeout(Duration::from_millis(1_000))
        .build()
        .expect("client");
    let t0 = Instant::now();
    let r = block_on(
        c.send(Request::post(format!("http://127.0.0.1:{port}/up")).body(vec![0u8; 256 << 20])),
    );
    eprintln!(
        "stalled upload: {:?} after {:?}",
        r.as_ref().map(|r| r.status),
        t0.elapsed()
    );
    assert!(
        matches!(
            r,
            Err(NetError::Timeout {
                phase: TimeoutPhase::Idle
            })
        ),
        "{r:?}"
    );
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

#[test]
fn loopback_websocket_close_overlaps_pending_receive() {
    let _g = serial();
    let port = ws_echo_server(WsCloseReply::Echo);
    let c = loopback();
    block_on(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("connect");
        let mut recv = pin!(ws.recv());
        assert!(poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx).is_pending())).await);
        // A receive is in flight: close goes out on the send lane anyway.
        ws.close(1000, "bye").await.expect("close");
        assert_eq!(
            recv.await.expect("close frame"),
            WsMessage::Close(Some((1000, "bye".into())))
        );
    });
    wait_zero(&LIVE_WS, "websocket after close");
}

#[test]
fn loopback_websocket_message_cap_and_cancelled_waiters() {
    let _g = serial();
    let port = ws_echo_server(WsCloseReply::Echo);
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .max_ws_message(1_000)
        .build()
        .expect("client");
    block_on(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("connect");
        // A cancelled receive leaves no waiter behind.
        {
            let mut recv = pin!(ws.recv());
            assert!(poll_fn(|cx| Poll::Ready(recv.as_mut().poll(cx).is_pending())).await);
            assert_eq!(ws.inner.waiting(), 1);
        }
        assert_eq!(ws.inner.waiting(), 0, "cancelled waiter unregistered");
        ws.send(WsMessage::binary(vec![1u8; 1_000]))
            .await
            .expect("send");
        assert_eq!(
            ws.recv()
                .await
                .expect("at the cap")
                .payload()
                .map(Bytes::len),
            Some(1_000)
        );
        ws.send(WsMessage::binary(vec![2u8; 5_000]))
            .await
            .expect("send");
        assert_eq!(ws.recv().await, Err(NetError::BodyLimit(1_000)));
    });
    wait_zero(&LIVE_WS, "websocket after cap");
}

/// The idle timeout fires on time, not on `WinHTTP`'s coarse tick (which
/// turns any receive timeout up to 4 s into 4 s): before the head, between
/// body bytes, and only when there is no progress.
#[test]
fn idle_timeout_is_precise() {
    static SILENT: &[Step] = &[Step::Hold];
    static STALLED_BODY: &[Step] = &[
        Step::Write(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab"),
        Step::Hold,
    ];
    let _g = serial();
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .idle_timeout(Duration::from_millis(500))
        .build()
        .expect("client");
    let idle = Err(NetError::Timeout {
        phase: TimeoutPhase::Idle,
    });
    // A POST (an LLM request) waits for its head like a GET once sent.
    for (script, body) in [(SILENT, 0), (SILENT, 64 << 10), (STALLED_BODY, 0)] {
        let (port, _) = script_server(script);
        let t0 = Instant::now();
        let r = block_on(async {
            let url = format!("http://127.0.0.1:{port}/");
            let req = if body == 0 {
                Request::get(url)
            } else {
                Request::post(url).body(vec![b'x'; body])
            };
            c.send(req).await?.bytes().await
        });
        let took = t0.elapsed();
        eprintln!("500 ms idle: {r:?} after {took:?}");
        assert_eq!(r, idle);
        assert!(
            (Duration::from_millis(450)..Duration::from_millis(1_500)).contains(&took),
            "{took:?}"
        );
    }
    // A body trickling one byte per 200 ms makes progress: never idle.
    let port = loopback_server(|mut conn| {
        if conn.head().is_some() {
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n");
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(200));
                let _ = conn.write_all(b"x");
            }
        }
    });
    let body = block_on(async {
        c.send(Request::get(format!("http://127.0.0.1:{port}/")))
            .await?
            .bytes()
            .await
    });
    assert_eq!(body.as_deref(), Ok(&b"xxxxxxxx"[..]));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// How a [`closing_server`] connection ends.
#[derive(Clone, Copy)]
enum Close {
    /// Answer the first request (kept alive), close `ms` later without
    /// reading more: a request arriving meanwhile is never processed.
    Stale(u64),
    /// Read the first request's head and a little body, then close.
    MidUpload,
    /// Answer the first request; read the second whole, then close unanswered.
    AfterSecond,
}

/// Loopback server logging `METHOD path` of every request it processed
/// (read whole) or, for [`Close::MidUpload`], started reading.
fn closing_server(close: Close) -> (u16, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let port = loopback_server(move |mut conn| {
        let line = |head: &str| head.split(' ').take(2).collect::<Vec<_>>().join(" ");
        let Some(head) = conn.head() else {
            return;
        };
        if matches!(close, Close::MidUpload) {
            crate::util::lock(&seen).push(line(&head));
            let _ = conn.read(&mut [0u8; 1024]);
            return;
        }
        if conn.body(&head).is_none() {
            return;
        }
        crate::util::lock(&seen).push(line(&head));
        let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        match close {
            Close::Stale(ms) => std::thread::sleep(Duration::from_millis(ms)),
            Close::AfterSecond => {
                if let Some(head) = conn.head()
                    && conn.body(&head).is_some()
                {
                    crate::util::lock(&seen).push(line(&head));
                }
            }
            Close::MidUpload => {}
        }
    });
    (port, log)
}

/// One resend rule on both stacks ([`crate::policy::resend`]): a request
/// that met a kept-alive connection the server was closing goes out again
/// once and is processed once; a fresh connection cut mid-upload is not
/// resent; a reused connection dropped after the server read the whole
/// request is resent (Chromium's accepted trade-off: processed twice).
/// `WinHTTP` may also leave a request on the closing connection unreported:
/// that one ends `Timeout { Connect }` and is never processed.
#[test]
fn resend_only_after_a_stale_keepalive() {
    let _g = serial();
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let upload = |port: u16, path: &str, len: usize| {
        Request::post(format!("http://127.0.0.1:{port}{path}")).body(vec![b'x'; len])
    };
    let send = |req: Request| block_on(async { c.send(req).await?.bytes().await });
    // `true` answered, `false` lost by WinHTTP (see `transfer`'s deadlines).
    let answered = |r: Result<Bytes, NetError>, what: &str| match r {
        Ok(b) if b == b"ok"[..] => true,
        #[cfg(not(feature = "winsock-transport"))]
        Err(NetError::Timeout {
            phase: TimeoutPhase::Connect,
        }) => false,
        r => panic!("{what}: {r:?}"),
    };
    let (port, log) = closing_server(Close::Stale(5));
    let mut want = Vec::new();
    for i in 0..40u64 {
        let path = format!("/p{i}");
        if answered(send(upload(port, &path, 64)), &path) {
            want.push(format!("POST {path}"));
        }
        // Land the next request around the server's close.
        std::thread::sleep(Duration::from_micros(4_000 + 500 * (i % 4)));
    }
    assert!(want.len() >= 38, "WinHTTP losses are rare: {want:?}");
    assert_eq!(
        *crate::util::lock(&log),
        want,
        "each answered one processed exactly once"
    );

    // Several pooled connections closing together: a resend can meet
    // another stale one, and goes again.
    let (port, log) = closing_server(Close::Stale(5));
    let mut n = 0;
    for i in 0..10u64 {
        let burst = (0..4).map(|j| {
            let c = &c;
            async move {
                c.send(upload(port, &format!("/b{i}-{j}"), 64))
                    .await?
                    .bytes()
                    .await
            }
        });
        for r in block_on(futures_util::future::join_all(burst)) {
            n += usize::from(answered(r, &format!("burst {i}")));
        }
        std::thread::sleep(Duration::from_micros(4_000 + 500 * (i % 4)));
        n += usize::from(answered(
            send(upload(port, &format!("/n{i}"), 64)),
            &format!("after burst {i}"),
        ));
    }
    let seen = crate::util::lock(&log).clone();
    assert_eq!(
        seen.len(),
        n,
        "each answered one processed exactly once: {seen:?}"
    );

    let (port, log) = closing_server(Close::MidUpload);
    let r = block_on(c.send(upload(port, "/up", 8 << 20)));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(*crate::util::lock(&log), ["POST /up"], "fresh: not resent");

    let (port, log) = closing_server(Close::AfterSecond);
    send(upload(port, "/a", 3)).expect("first");
    assert_eq!(send(upload(port, "/b", 3)).as_deref(), Ok(&b"ok"[..]));
    assert_eq!(
        *crate::util::lock(&log),
        ["POST /a", "POST /b", "POST /b"],
        "reused, nothing answered: resent"
    );
}

/// The connect deadline holds until the request head is written, on time:
/// a TLS handshake the server never answers fails `Connect` (WinHTTP's own
/// timers leave it waiting: idle is unset), and a response slower than the
/// connect deadline is not cut once the head is out.
#[test]
fn connect_deadline_until_the_head_is_written() {
    let _g = serial();
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let silent = loopback_server(|mut conn| {
        let _ = conn.read(&mut [0u8; 4096]);
        std::thread::sleep(Duration::from_secs(10));
    });
    let t0 = Instant::now();
    let r = block_on(c.send(Request::get(format!("https://127.0.0.1:{silent}/"))));
    let took = t0.elapsed();
    assert_eq!(
        r.err(),
        Some(NetError::Timeout {
            phase: TimeoutPhase::Connect
        })
    );
    assert!(took < Duration::from_millis(1_500), "{took:?}");
    // The WebSocket upgrade too.
    let t0 = Instant::now();
    let r = block_on(c.connect_ws(Request::get(format!("wss://127.0.0.1:{silent}/"))));
    let took = t0.elapsed();
    assert_eq!(
        r.err(),
        Some(NetError::Timeout {
            phase: TimeoutPhase::Connect
        })
    );
    assert!(took < Duration::from_millis(1_500), "{took:?}");

    let slow = loopback_server(|mut conn| {
        if conn.head().is_some() {
            std::thread::sleep(Duration::from_millis(1_200));
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });
    let r = block_on(async {
        c.send(Request::get(format!("http://127.0.0.1:{slow}/")))
            .await?
            .bytes()
            .await
    });
    assert_eq!(r.as_deref(), Ok(&b"ok"[..]));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// Budgets at the edges: a zero connect budget fails at once (its timer
/// was already due, so nothing would have woken it), and an upgrade whose
/// `101` never comes fails within the connect budget, with `idle` unset
/// (`WinHTTP`'s receive timeout is then off; the Winsock stack bounds the
/// whole upgrade by it the same way).
#[test]
fn deadlines_at_the_edges_still_fire() {
    let _g = serial();
    let silent = loopback_server(|mut conn| {
        let _ = conn.read(&mut [0u8; 4096]);
        std::thread::sleep(Duration::from_secs(10));
    });
    let zero = builder()
        .proxy(crate::ProxyOptions::None)
        .connect_timeout(Duration::ZERO)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let t0 = Instant::now();
    let r = block_on(zero.send(Request::get(format!("http://127.0.0.1:{silent}/"))));
    assert_eq!(r.err(), Some(NetError::timeout(TimeoutPhase::Connect)));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());

    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .connect_timeout(Duration::from_millis(500))
        .build()
        .expect("client");
    let t0 = Instant::now();
    let r = block_on(c.connect_ws(Request::get(format!("ws://127.0.0.1:{silent}/"))));
    assert_eq!(r.err(), Some(NetError::timeout(TimeoutPhase::Connect)));
    assert!(
        t0.elapsed() < Duration::from_millis(1_500),
        "{:?}",
        t0.elapsed()
    );
    wait_zero(&LIVE_TRANSFERS, "transfers");
    wait_zero(&LIVE_WS, "sockets");
}

/// `WinHTTP` can accept a request that met a kept-alive connection the
/// server was closing and never report on it again (about 1 in 4,000 such
/// races here, reproduced without this crate). The connect deadline bounds
/// it: every request ends `Ok` or `Timeout { Connect }`, none runs into the
/// total timeout. Slow and timing-dependent, so not in the default run.
#[test]
#[ignore = "stress: 12,000 requests against closing keep-alive connections"]
fn stale_keepalive_race_is_bounded() {
    let c = Arc::new(
        builder()
            .proxy(crate::ProxyOptions::None)
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client"),
    );
    let stuck = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let threads: Vec<_> = (0..8u64)
        .map(|t| {
            let (c, stuck) = (Arc::clone(&c), Arc::clone(&stuck));
            std::thread::spawn(move || {
                let (port, _log) = closing_server(Close::Stale(5));
                for i in 0..1_500u64 {
                    let req = Request::post(format!("http://127.0.0.1:{port}/t{t}-{i}"))
                        .body(vec![b'x'; 64]);
                    match block_on(async { c.send(req).await?.bytes().await }) {
                        Ok(_) => {}
                        Err(NetError::Timeout {
                            phase: TimeoutPhase::Connect,
                        }) => {
                            stuck.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => panic!("thread {t} turn {i}: {e:?}"),
                    }
                    std::thread::sleep(Duration::from_micros(4_000 + 500 * (i % 4)));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().expect("thread");
    }
    eprintln!(
        "{} of 12000 bounded by the connect deadline",
        stuck.load(Ordering::Relaxed)
    );
}

/// Winsock build, `Http3`: real origins answer over our QUIC; an origin
/// with no UDP listener (silently dropped, as on a network blocking UDP)
/// falls back to TCP within the handshake budget once, then goes straight
/// to TCP while penalized.
#[cfg(feature = "winsock-transport")]
#[test]
#[ignore = "network"]
fn live_winsock_http3_and_udp_fallback() {
    let _g = serial();
    let client = builder()
        .http_version(HttpVersionPref::Http3)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    block_on(async {
        for url in [
            "https://cloudflare-quic.com/",
            "https://www.google.com/",
            "https://quic.nginx.org/",
        ] {
            let start = Instant::now();
            let resp = client.send(Request::get(url)).await.expect(url);
            let (v, s) = (resp.version(), resp.status);
            let n = resp.bytes().await.expect("body").len();
            eprintln!("{url}: {v:?} {s} {n} B in {:?}", start.elapsed());
            assert_eq!(v, Some(Version::HTTP_3), "{url}");
        }
        // No HTTP/3 there: UDP 443 goes unanswered.
        let tcp_only = "https://github.com/";
        let mut times = Vec::new();
        for _ in 0..2 {
            let start = Instant::now();
            let resp = client.send(Request::get(tcp_only)).await.expect(tcp_only);
            let v = resp.version();
            drop(resp.bytes().await);
            times.push(start.elapsed());
            assert_ne!(v, Some(Version::HTTP_3), "no QUIC there");
        }
        eprintln!(
            "{tcp_only} via TCP: first {:?}, then {:?}",
            times[0], times[1]
        );
        assert!(
            times[0] < Duration::from_secs(5),
            "fallback within the budget"
        );
        assert!(times[1] < times[0], "penalized: no second QUIC wait");
        // Its edge refuses SChannel's QUIC ClientHello (TLS internal_error;
        // MsQuic on SChannel too): TCP at once, no budget spent.
        let start = Instant::now();
        let resp = client
            .send(Request::get("https://www.apple.com/"))
            .await
            .expect("apple");
        let v = resp.version();
        drop(resp.bytes().await);
        eprintln!("www.apple.com: {v:?} in {:?}", start.elapsed());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "refused handshake falls back fast"
        );
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// HTTP/3 requests that start together for an origin share one dial
/// (`dial.rs`): a pilot connects, the rest wait. No QUIC listener and a TCP
/// server that drops every connection fail the pilot (after `WinHTTP`'s
/// TCP fallback), and its waiters fail with that error instead of each
/// dialing the dead origin again. A request that starts after that dial
/// ended dials again (a failure is not remembered).
///
/// "Together" is made exact: all eight are admitted in one poll pass on
/// this thread, and the server holds every connection until then, so the
/// pilot cannot fail before the last one is held. (With one thread per
/// request a loaded machine started some after the pilot had failed: each
/// such late request rightly dialed again, and the count went past 2.)
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn concurrent_first_requests_share_one_dial() {
    let _g = serial();
    let accepts = Arc::new(AtomicUsize::new(0));
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (seen, held) = (Arc::clone(&accepts), Arc::clone(&release));
    let port = loopback_server(move |conn| {
        seen.fetch_add(1, Ordering::SeqCst);
        let (open, cv) = &*held;
        drop(cv.wait_while(crate::util::lock(open), |open| !*open));
        drop(conn);
    });
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .timeout(Duration::from_secs(30))
        .http_version(HttpVersionPref::Http3)
        .build()
        .expect("client");
    let url = format!("https://127.0.0.1:{port}/");
    let mut sends: Vec<_> = (0..8)
        .map(|_| Some(Box::pin(c.send(Request::get(url.clone())))))
        .collect();
    let mut errors = Vec::new();
    let mut first = true;
    block_on(poll_fn(|cx| {
        for slot in &mut sends {
            if let Some(f) = slot
                && let Poll::Ready(r) = f.as_mut().poll(cx)
            {
                errors.push(r.err());
                *slot = None;
            }
        }
        if std::mem::take(&mut first) {
            // Every request is in the gate now: let the pilot's connection fail.
            *crate::util::lock(&release.0) = true;
            release.1.notify_all();
        }
        if sends.iter().all(Option::is_none) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }));
    assert!(errors.iter().all(Option::is_some), "{errors:?}");
    let n = accepts.load(Ordering::SeqCst);
    assert!(n <= 2, "{n} connections for 8 requests: {errors:?}");
    // The dial is over: the next request dials (and fails) on its own.
    assert!(block_on(c.send(Request::get(url.clone()))).is_err());
    assert!(accepts.load(Ordering::SeqCst) > n, "a later request dials again");
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// A pilot cancelled as it starts (its deadline already passed) still ends
/// its dial: the next HTTP/3 request to the origin is not held forever.
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn cancelled_pilot_ends_its_dial() {
    let _g = serial();
    let port = loopback_server(drop);
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .http_version(HttpVersionPref::Http3)
        .build()
        .expect("client");
    let url = format!("https://127.0.0.1:{port}/");
    for _ in 0..20 {
        let early = RequestOptions::new().timeout(Duration::from_nanos(1));
        assert!(block_on(c.send(Request::get(url.clone()).options(early))).is_err());
        let next = RequestOptions::new().timeout(Duration::from_secs(10));
        let err = block_on(c.send(Request::get(url.clone()).options(next))).err();
        assert!(
            !matches!(err, Some(NetError::Timeout { .. }) | None),
            "held behind a dead dial: {err:?}"
        );
    }
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// Requests held behind a stalled pilot and then cancelled (their total
/// deadline) are freed at once, not when the pilot settles: the dial queue
/// keeps no ended request alive.
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn cancelled_waiters_leave_a_stalled_dial() {
    let _g = serial();
    // Accepts and never answers the TLS handshake: the pilot stalls.
    let port = loopback_server(|mut conn| {
        let mut sink = [0u8; 512];
        while matches!(conn.read(&mut sink), Ok(n) if n > 0) {}
    });
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .http_version(HttpVersionPref::Http3)
        .build()
        .expect("client");
    let url = format!("https://127.0.0.1:{port}/");
    std::thread::scope(|s| {
        let pilot = s.spawn(|| {
            let slow = RequestOptions::new().timeout(Duration::from_secs(6));
            block_on(c.send(Request::get(url.clone()).options(slow))).err()
        });
        std::thread::sleep(Duration::from_millis(200));
        let waiters: Vec<_> = (0..16)
            .map(|_| {
                s.spawn(|| {
                    let quick = RequestOptions::new().timeout(Duration::from_millis(300));
                    block_on(c.send(Request::get(url.clone()).options(quick))).err()
                })
            })
            .collect();
        for w in waiters {
            let err = w.join().expect("join");
            assert!(matches!(err, Some(NetError::Timeout { .. })), "{err:?}");
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while LIVE_TRANSFERS.load(Ordering::SeqCst) > 1 {
            assert!(
                Instant::now() < deadline && !pilot.is_finished(),
                "cancelled waiters kept alive by the dial: {}",
                LIVE_TRANSFERS.load(Ordering::SeqCst)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !pilot.is_finished(),
            "the pilot settled first; the test proves nothing"
        );
        assert!(pilot.join().expect("join").is_some());
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// After the peer's close frame no data message goes out, only our close:
/// a send after `recv` returned the close fails at once.
#[test]
#[cfg(not(feature = "winsock-transport"))]
fn data_after_a_peer_close_is_refused() {
    let _g = serial();
    let port = loopback_server(|mut conn| {
        accept_ws(&mut conn);
        // Close 1001 "away", unmasked (server to client).
        conn.write_all(&[0x88, 0x06, 0x03, 0xe9, b'a', b'w', b'a', b'y'])
            .expect("close");
        let mut sink = [0u8; 256];
        while matches!(conn.read(&mut sink), Ok(n) if n > 0) {}
    });
    let c = builder()
        .proxy(crate::ProxyOptions::None)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    block_on(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("connect");
        assert_eq!(
            ws.recv().await.expect("peer close"),
            WsMessage::Close(Some((1001, "away".into())))
        );
        assert!(
            ws.send(WsMessage::text("late")).await.is_err(),
            "data after the peer's close"
        );
        let _ = ws.close(1000, "").await;
    });
    wait_zero(&LIVE_WS, "websocket after a peer close");
}
