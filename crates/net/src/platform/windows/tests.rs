//! `WinHTTP` backend tests. `live_*` tests hit the real network
//! (`cargo test -p net -- --ignored live_`); they share the live-context
//! counters, so they run one at a time.

use std::future::{Future, poll_fn};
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

/// Loopback HTTP/1.1 server answering every request with `ok`.
fn ok_server() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0u8];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let _ = conn
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    });
    port
}

#[test]
fn proxy_cache_fails_over_and_resolves() {
    use super::proxy::{Hop, Route};
    let port = ok_server();
    let c = Client::builder()
        .proxy_resolution(crate::ProxyResolution::PerOrigin)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let session = c.inner.backend.session().expect("session");
    let cache = session.proxies.as_ref().expect("per-origin cache");
    // `.invalid` never resolves, so an answer proves the proxy hop was used.
    // Nothing listens on port 1: that hop is refused, the next one answers.
    let dead = super::ffi::wide("http://127.0.0.1:1").into_boxed_slice();
    let live = super::ffi::wide(&format!("http://127.0.0.1:{port}")).into_boxed_slice();
    let proxied = "http://net-test.invalid/";
    let origin = Origin::of(&proxied.parse().expect("uri")).expect("origin");
    cache.seed(
        &origin,
        Route::new(vec![Hop::Proxy(dead.clone()), Hop::Proxy(live)]),
    );
    block_on(async {
        // Failover, then the penalised hop is skipped; then a real
        // resolution (no proxy configured here: DIRECT).
        let direct = format!("http://127.0.0.1:{port}/");
        for url in [proxied, proxied, &direct, &direct] {
            let r = c.send(Request::get(url)).await.expect("GET");
            assert!(r.status.is_success(), "{url}: {}", r.status);
            assert_eq!(text(r).await, "ok");
        }
    });
    assert!(cache.is_bad(&dead));
}

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Minimal executor (no runtime): park until woken. A lost wakeup in the
/// backend shows up as a hang, not as a hidden retry.
fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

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

fn client() -> Client {
    Client::builder()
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
        eprintln!("[{:?}] GET {} {:?}", t0.elapsed(), r.status, r.version);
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
    let c = Client::builder()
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
    assert!(start.elapsed() < Duration::from_secs(6));
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

/// No idle timeout set: a stream quiet for longer than `WinHTTP`'s default
/// 30 s receive timeout must stay alive (SSE-style). Public endpoints cap
/// their delays at 10 s, so a loopback server goes quiet for 35 s instead.
#[test]
#[ignore = "slow (35 s)"]
fn live_quiet_stream_outlives_default_receive_timeout() {
    use std::io::{Read, Write};
    let _g = serial();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        let mut req = [0u8; 4096];
        let _ = s.read(&mut req).expect("request");
        s.write_all(
            b"HTTP/1.1 200 OK
Content-Type: text/event-stream
Content-Length: 2

a",
        )
        .expect("head");
        std::thread::sleep(Duration::from_secs(35));
        s.write_all(b"b").expect("tail");
    });
    let c = Client::builder()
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
    server.join().expect("server");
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
            .header("authorization", "Bearer s3cret");
        assert!(
            text(c.send(same).await.expect("same origin"))
                .await
                .contains("s3cret")
        );
        let cross = Request::get(
            "https://httpbin.org/redirect-to?url=https%3A%2F%2Fwww.httpbin.org%2Fheaders",
        )
        .header("authorization", "Bearer s3cret")
        .header("cookie", "c=1")
        .header("x-keep", "yes");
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
    let c = Client::builder()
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
            let (version, alt) = (r.version, r.headers.get("alt-svc").cloned());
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
            eprintln!("httpbin.org: {:?} in {:?}", r.version, t.elapsed());
            assert!(t.elapsed() < Duration::from_secs(3), "no QUIC stall");
            assert_ne!(r.version, Some(Version::HTTP_3));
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
        let mut body = r.into_body();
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
    let c = Client::builder()
        .body_high_water(64 * 1024)
        .body_low_water(16 * 1024)
        .build()
        .expect("client");
    let start = Instant::now();
    let total = block_on(async {
        let r = c.send(Request::get(BIG)).await.expect("big");
        eprintln!("10 MB: {} {:?}", r.status, r.version);
        let mut body = r.into_body();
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
            let _ = poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx))).await;
            std::thread::sleep(Duration::from_millis(300));
            let _ = poll_fn(|cx| Poll::Ready(r.as_mut().poll(cx))).await;
        }
        drop(ws);
        wait_zero(&LIVE_WS, "websocket after drop with pending recv");
    });
    wait_zero(&LIVE_TRANSFERS, "transfers");
}

// —— loopback WebSocket ————————————————————————————————————————————————————

/// SHA-1 + base64 of `key ‖ GUID`: the `Sec-WebSocket-Accept` value.
#[expect(clippy::many_single_char_names, reason = "FIPS 180-4 variable names")]
fn ws_accept(key: &str) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut msg = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").into_bytes();
    let bits = (msg.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5A82_7999),
                20..40 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let digest: Vec<u8> = h.iter().flat_map(|x| x.to_be_bytes()).collect();
    let mut out = String::new();
    for c in digest.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() {
                char::from(B64[(n >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    out
}

/// Loopback echo server: one connection, frames echoed as received
/// (opcode and FIN kept, so fragments come back as fragments); a close
/// frame is echoed and ends the connection.
fn ws_echo_server() -> u16 {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let (conn, _) = listener.accept().expect("accept");
        let mut w = conn.try_clone().expect("clone");
        let mut r = BufReader::new(conn);
        let mut key = String::new();
        loop {
            let mut line = String::new();
            r.read_line(&mut line).expect("head");
            if let Some((name, v)) = line.split_once(':')
                && name.eq_ignore_ascii_case("sec-websocket-key")
            {
                key = v.trim().to_owned();
            }
            if line == "\r\n" {
                break;
            }
        }
        let accept = ws_accept(&key);
        write!(
            w,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .expect("101");
        loop {
            let mut hdr = [0u8; 2];
            if r.read_exact(&mut hdr).is_err() {
                return;
            }
            let mut len = u64::from(hdr[1] & 0x7f);
            if len == 126 {
                let mut b = [0u8; 2];
                r.read_exact(&mut b).expect("len16");
                len = u64::from(u16::from_be_bytes(b));
            } else if len == 127 {
                let mut b = [0u8; 8];
                r.read_exact(&mut b).expect("len64");
                len = u64::from_be_bytes(b);
            }
            let mut mask = [0u8; 4];
            r.read_exact(&mut mask).expect("mask");
            let mut payload = vec![0u8; usize::try_from(len).expect("len")];
            r.read_exact(&mut payload).expect("payload");
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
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
            w.write_all(&frame).expect("echo");
            if hdr[0] & 0x0f == 8 {
                return;
            }
        }
    });
    port
}

#[test]
fn loopback_websocket_echo() {
    let _g = serial();
    let port = ws_echo_server();
    let c = Client::builder()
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
