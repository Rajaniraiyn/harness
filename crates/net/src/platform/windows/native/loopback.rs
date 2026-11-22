//! Native transport over loopback: framing, keep-alive reuse, redirects,
//! timeouts and cancellation through the public `Client` API.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::platform::windows::tests::{Wire, accept_ws, listen, loopback_server};
use crate::{Client, NetError, Request, TimeoutPhase};

mod auth;

/// One parsed request as the test server saw it.
#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub method: String,
    pub path: String,
    pub head: String,
    pub body: Vec<u8>,
}

type Handler = Arc<dyn Fn(&Seen) -> Vec<u8> + Send + Sync>;

/// Loopback HTTP/1.1 server; returns its port and the accepted-connection count.
pub(super) fn server(handler: Handler) -> (u16, Arc<AtomicUsize>) {
    let accepts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepts);
    let port = loopback_server(move |conn| {
        count.fetch_add(1, Ordering::SeqCst);
        serve(conn, &handler);
    });
    (port, accepts)
}

fn serve(mut conn: Wire, handler: &Handler) {
    while let Some(head) = conn.head() {
        let Some(body) = conn.body(&head) else { return };
        let mut parts = head.split(' ');
        let seen = Seen {
            method: parts.next().unwrap_or("").to_owned(),
            path: parts.next().unwrap_or("").to_owned(),
            body,
            head: head.to_string(),
        };
        let resp = handler(&seen);
        if conn.write_all(&resp).is_err() {
            return;
        }
        if String::from_utf8_lossy(&resp).contains("Connection: close") {
            return;
        }
    }
}

pub(super) fn native() -> Client {
    Client::builder()
        .proxy(crate::ProxyOptions::None)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client")
}

fn ok(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn framing_keepalive_and_methods() {
    let (port, accepts) = server(Arc::new(|r: &Seen| {
        match r.path.as_str() {
        "/len" => ok("hello"),
        "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n1;x\r\n!\r\n0\r\n\r\n".to_vec(),
        "/echo" => ok(&format!("{} {}", r.method, String::from_utf8_lossy(&r.body))),
        "/close" => b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nuntil-close".to_vec(),
        "/head" => b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n".to_vec(),
        "/gzip-head" => b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 42\r\n\r\n".to_vec(),
        "/gzip-304" => b"HTTP/1.1 304 Not Modified\r\nContent-Encoding: gzip\r\n\r\n".to_vec(),
        "/headers" => ok(&r.head.replace("\r\n", "|")),
        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
    }
    }));
    let c = native();
    let base = format!("http://127.0.0.1:{port}");
    rt::run(async {
        for _ in 0..3 {
            let r = c
                .send(Request::get(format!("{base}/len")))
                .await
                .expect("len");
            assert_eq!(r.status, 200);
            assert_eq!(r.version(), Some(crate::Version::HTTP_11));
            assert_eq!(&*r.text().await.expect("body"), "hello");
        }
        let r = c
            .send(Request::get(format!("{base}/chunked")))
            .await
            .expect("chunked");
        assert_eq!(&*r.text().await.expect("body"), "hello!");
        let r = c
            .send(Request::post(format!("{base}/echo")).body("data"))
            .await
            .expect("post");
        assert_eq!(&*r.text().await.expect("body"), "POST data");
        let r = c
            .send(Request::new(crate::Method::HEAD, format!("{base}/head")))
            .await
            .expect("head");
        assert!(r.bytes().await.expect("body").is_empty());
        // Bodyless answers describing a gzip representation: nothing to
        // decode, the coding still named.
        for (method, path) in [
            (crate::Method::HEAD, "/gzip-head"),
            (crate::Method::GET, "/gzip-304"),
        ] {
            let r = c
                .send(Request::new(method, format!("{base}{path}")))
                .await
                .expect(path);
            let coding = r.headers.get("content-encoding").map(http::HeaderValue::as_bytes);
            assert_eq!(coding, Some(&b"gzip"[..]), "{path}");
            assert!(r.bytes().await.expect(path).is_empty(), "{path}");
        }
        let r = c
            .send(Request::get(format!("{base}/headers")))
            .await
            .expect("headers");
        let echoed = r.text().await.expect("body").to_string();
        assert!(
            echoed.contains(&format!("Host: 127.0.0.1:{port}")),
            "{echoed}"
        );
        assert!(echoed.contains("user-agent: net/"), "{echoed}");
        assert!(
            echoed.contains("Accept-Encoding: gzip, deflate"),
            "{echoed}"
        );
        let r = c
            .send(Request::get(format!("{base}/missing")))
            .await
            .expect("404");
        assert_eq!(r.status, 404);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "one kept-alive connection"
        );
        let r = c
            .send(Request::get(format!("{base}/close")))
            .await
            .expect("close");
        assert_eq!(&*r.text().await.expect("body"), "until-close");
        let r = c
            .send(Request::get(format!("{base}/len")))
            .await
            .expect("after close");
        assert_eq!(&*r.text().await.expect("body"), "hello");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "close forced a new connection"
        );
    });
}

#[test]
fn redirects_rewrite_and_strip() {
    let (other, _) = server(Arc::new(|r: &Seen| ok(&r.head.replace("\r\n", "|"))));
    let (port, _) = server(Arc::new(move |r: &Seen| {
        match r.path.as_str() {
        "/303" => b"HTTP/1.1 303 See Other\r\nLocation: /echo\r\nContent-Length: 3\r\n\r\nabc".to_vec(),
        "/307" => b"HTTP/1.1 307 Temporary\r\nLocation: echo\r\nContent-Length: 0\r\n\r\n".to_vec(),
        "/loop" => b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n".to_vec(),
        "/cross" => format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other}/x\r\nContent-Length: 0\r\n\r\n"
        )
        .into_bytes(),
        "/echo" => ok(&format!("{} {}", r.method, String::from_utf8_lossy(&r.body))),
        _ => ok(""),
    }
    }));
    let c = native();
    let base = format!("http://127.0.0.1:{port}");
    rt::run(async {
        let r = c
            .send(Request::post(format!("{base}/303")).body("x"))
            .await
            .expect("303");
        assert_eq!(&*r.text().await.expect("body"), "GET ");
        let r = c
            .send(Request::post(format!("{base}/307")).body("keep"))
            .await
            .expect("307");
        assert_eq!(&*r.text().await.expect("body"), "POST keep");
        let r = c.send(Request::get(format!("{base}/loop"))).await;
        assert!(matches!(r, Err(NetError::TooManyRedirects)), "{r:?}");
        let none = crate::RequestOptions::new().redirects(crate::Redirects::NONE);
        let r = c
            .send(Request::get(format!("{base}/loop")).options(none))
            .await
            .expect("3xx");
        assert_eq!(r.status, 302);
        let r = c
            .send(
                Request::get(format!("{base}/cross"))
                    .header("authorization", "Bearer s3cret")
                    .expect("valid header")
                    .header("x-keep", "yes")
                    .expect("valid header"),
            )
            .await
            .expect("cross");
        let echoed = r.text().await.expect("body").to_string();
        assert!(!echoed.contains("s3cret"), "{echoed}");
        assert!(echoed.contains("x-keep: yes"), "{echoed}");
    });
}

/// A large first upload to a server that may challenge (loopback counts as
/// intranet) expects `100 Continue`; a server that ignores it gets the body
/// after the bounded wait, once, and is not made to wait again.
#[test]
fn expect_continue_once_per_server() {
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&heads);
    let (port, _) = server(Arc::new(move |r: &Seen| {
        log.lock()
            .expect("log")
            .push((r.head.to_ascii_lowercase(), r.body.len()));
        ok("x")
    }));
    let c = native();
    let url = format!("http://127.0.0.1:{port}/up");
    rt::run(async {
        for _ in 0..2 {
            let t = Instant::now();
            let r = c
                .send(Request::post(&url).body(vec![b'u'; 100 << 10]))
                .await;
            assert_eq!(r.expect("send").status, 200);
            eprintln!("upload took {:?}", t.elapsed());
        }
        // Small bodies never wait.
        c.send(Request::post(&url).body("s")).await.expect("small");
    });
    let heads = heads.lock().expect("log");
    let expects: Vec<_> = heads
        .iter()
        .map(|(h, n)| (h.contains("expect: 100-continue"), *n))
        .collect();
    assert_eq!(expects, [(true, 100 << 10), (false, 100 << 10), (false, 1)]);
}

/// `417 Expectation Failed` (RFC 9110 §10.1.1): the request goes again
/// without the expectation, whether the server refused it at the head or
/// only after the body arrived (the bounded wait had sent it).
#[test]
fn expectation_failed_is_repeated_without_it() {
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&heads);
    let (port, _) = server(Arc::new(move |r: &Seen| {
        let head = r.head.to_ascii_lowercase();
        let expects = head.contains("expect: 100-continue");
        log.lock().expect("log").push((expects, r.body.len()));
        if expects {
            b"HTTP/1.1 417 Expectation Failed\r\nContent-Length: 0\r\n\r\n".to_vec()
        } else {
            ok(&r.body.len().to_string())
        }
    }));
    let c = native();
    rt::run(async {
        let r = c
            .send(Request::post(format!("http://127.0.0.1:{port}/up")).body(vec![b'u'; 100 << 10]))
            .await
            .expect("send");
        assert_eq!(r.status, 200);
        assert_eq!(&*r.text().await.expect("body"), "102400");
    });
    assert_eq!(
        *heads.lock().expect("log"),
        [(true, 100 << 10), (false, 100 << 10)]
    );
}

#[test]
fn timeouts_and_errors() {
    let (port, _) = server(Arc::new(|r: &Seen| {
        if r.path == "/slow" {
            std::thread::sleep(Duration::from_millis(1500));
        }
        if r.path == "/garbage" {
            return b"HTTP/1.1 200 OK\r\nContent-Length: zz\r\n\r\n".to_vec();
        }
        ok("x")
    }));
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .idle_timeout(Duration::from_millis(300))
        .build()
        .expect("client");
    let base = format!("http://127.0.0.1:{port}");
    rt::run(async {
        let t = Instant::now();
        let r = c.send(Request::get(format!("{base}/slow"))).await;
        assert!(
            matches!(
                r,
                Err(NetError::Timeout {
                    phase: TimeoutPhase::Idle
                })
            ),
            "{r:?}"
        );
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let r = c.send(Request::get(format!("{base}/garbage"))).await;
        assert!(matches!(r, Err(NetError::Protocol(_))), "{r:?}");
        let r = c.send(Request::get("http://127.0.0.1:1/")).await;
        assert!(matches!(r, Err(NetError::Connect(_))), "{r:?}");
        let r = c.send(Request::get("http://net-test.invalid/")).await;
        assert!(matches!(r, Err(NetError::Dns(_))), "{r:?}");
    });
}

#[test]
fn streams_big_body_with_backpressure_and_cancel() {
    const LEN: usize = 8 * 1024 * 1024;
    let (port, _) = server(Arc::new(|r: &Seen| {
        let n = if r.path == "/big" { LEN } else { 0 };
        let mut v = format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\n").into_bytes();
        v.resize(v.len() + n, b'z');
        v
    }));
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .build()
        .expect("client");
    let url = format!("http://127.0.0.1:{port}/big");
    rt::run(async {
        let r = c.send(Request::get(url.clone())).await.expect("big");
        let mut body = r.body;
        let mut n = 0;
        let mut chunks = 0;
        while let Some(chunk) = std::future::poll_fn(|cx| {
            futures_core::Stream::poll_next(std::pin::Pin::new(&mut body), cx)
        })
        .await
        {
            n += chunk.expect("chunk").len();
            chunks += 1;
            if chunks % 32 == 0 {
                rt::sleep(Duration::from_millis(1)).await;
            }
        }
        assert_eq!(n, LEN);
        // Dropped mid-body: the exchange task stops; the next request still works.
        let r = c.send(Request::get(url.clone())).await.expect("big again");
        drop(r);
        let r = c.send(Request::get(url)).await.expect("after cancel");
        assert_eq!(r.bytes().await.expect("body").len(), LEN);
    });
}

/// A parked connection the server closes is evicted by its FIN (no
/// request, no timer tick), and the watcher then exits.
#[test]
fn parked_connection_closed_by_server_is_evicted() {
    let (listener, port) = listen();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        let mut buf = [0u8; 1024];
        let _ = conn.read(&mut buf);
        conn.write_all(&ok("x")).expect("write");
        std::thread::sleep(Duration::from_millis(100));
        // Keep-alive promised, then closed while parked.
    });
    let c = native();
    let pool = &c.inner.backend.native.shared.pool;
    rt::run(async {
        let r = c
            .send(Request::get(format!("http://127.0.0.1:{port}/")))
            .await
            .expect("send");
        assert_eq!(&*r.text().await.expect("body"), "x");
        assert_eq!(pool.parked(), (1, true), "parked and watched");
        let t = Instant::now();
        while pool.parked() != (0, false) {
            assert!(t.elapsed() < Duration::from_secs(5), "{:?}", pool.parked());
            rt::sleep(Duration::from_millis(10)).await;
        }
    });
}

/// A connection opened on an earlier network generation is never reused:
/// the next request dials afresh and the old one closes.
#[test]
fn connection_from_another_network_is_not_reused() {
    let (port, accepts) = server(Arc::new(|_: &Seen| ok("n")));
    let c = native();
    let pool = &c.inner.backend.native.shared.pool;
    rt::run(async {
        let url = format!("http://127.0.0.1:{port}/");
        let r = c.send(Request::get(url.clone())).await.expect("first");
        assert_eq!(&*r.text().await.expect("body"), "n");
        assert_eq!(pool.parked().0, 1);
        pool.age_parked();
        let r = c.send(Request::get(url)).await.expect("second");
        assert_eq!(&*r.text().await.expect("body"), "n");
        assert_eq!(pool.parked().0, 1, "only the new connection is parked");
    });
    assert_eq!(accepts.load(Ordering::SeqCst), 2, "dialed afresh");
}

/// `max_connections_per_host`: concurrent requests share the capped
/// connections instead of opening more.
#[test]
fn per_host_cap_queues_requests() {
    let (port, accepts) = server(Arc::new(|_: &Seen| {
        std::thread::sleep(Duration::from_millis(50));
        ok("y")
    }));
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .max_connections_per_host(std::num::NonZeroUsize::new(2).expect("2"))
        .build()
        .expect("client");
    rt::run(async {
        let joins: Vec<_> = (0..6)
            .map(|_| {
                let c = c.clone();
                rt::spawn(async move {
                    let r = c
                        .send(Request::get(format!("http://127.0.0.1:{port}/")))
                        .await
                        .expect("send");
                    r.text().await.expect("body").to_string()
                })
            })
            .collect();
        for j in joins {
            assert_eq!(j.await, "y");
        }
    });
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "capped at two connections"
    );
}

/// A WebSocket quiet past `AT_RISK` pings with the next send; a peer that
/// answers keeps it (its pong clears the probe), a silent one fails the
/// waiting `recv` once the probe expires. No timer otherwise.
#[test]
fn websocket_probe_on_use() {
    use crate::ws::WsMessage;
    #[derive(Clone, Copy, PartialEq)]
    enum Peer {
        /// Pongs pings and echoes messages.
        Answers,
        /// Reads and stays silent.
        Silent,
    }
    fn peer(kind: Peer) -> u16 {
        let (listener, port) = listen();
        std::thread::spawn(move || {
            let mut conn = Wire::new(listener.accept().expect("accept").0);
            accept_ws(&mut conn);
            loop {
                // Client frames: masked, short payloads only.
                let mut hdr = [0u8; 6];
                if conn.read_exact(&mut hdr).is_err() {
                    return;
                }
                let len = usize::from(hdr[1] & 0x7f);
                let mut payload = vec![0u8; len];
                conn.read_exact(&mut payload).expect("payload");
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= hdr[2 + i % 4];
                }
                let op = hdr[0] & 0x0f;
                if kind == Peer::Answers && (op == 9 || op == 1) {
                    let mut frame = vec![0x80 | if op == 9 { 10 } else { 1 }, len as u8];
                    frame.extend_from_slice(&payload);
                    conn.write_all(&frame).expect("reply");
                }
            }
        });
        port
    }
    let c = native();
    rt::run(async {
        for kind in [Peer::Answers, Peer::Silent] {
            let port = peer(kind);
            let ws = c
                .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
                .await
                .expect("upgrade");
            let native_ws = &ws.inner;
            let at = native_ws.quiet(Duration::from_millis(200)).expect("uptime");
            ws.send(WsMessage::text("hi")).await.expect("send");
            assert!(native_ws.probe_until(at), "a ping went out with the send");
            let started = Instant::now();
            let r = ws.recv().await;
            if kind == Peer::Answers {
                assert!(
                    matches!(r, Ok(WsMessage::Text(ref text)) if &text[..] == b"hi"),
                    "{r:?}"
                );
                assert!(!native_ws.probe_until(at), "the pong cleared it");
            } else {
                assert!(
                    matches!(
                        r,
                        Err(NetError::Timeout {
                            phase: TimeoutPhase::Idle
                        })
                    ),
                    "{r:?}"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(2),
                    "{:?}",
                    started.elapsed()
                );
            }
        }
    });
}

/// A peer that floods pings and never reads the pongs is not buffered for
/// without bound: `recv` stops reading once the pongs back up, so the
/// flood blocks on the peer (each 2-byte ping costs a 6-byte masked pong).
#[test]
fn websocket_ping_flood_is_bounded_by_the_peer() {
    const FLOOD: usize = 16 << 20;
    let (listener, port) = listen();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let peer = std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        conn.stream()
            .set_write_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        let batch = [0x89u8, 0].repeat(32 << 10);
        let mut sent = 0;
        while sent < FLOOD && conn.write_all(&batch).is_ok() {
            sent += batch.len();
        }
        flag.store(true, Ordering::Release);
        sent
    });
    let c = native();
    rt::run(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("upgrade");
        let recv = rt::spawn(async move {
            let _ = ws.recv().await;
        });
        while !done.load(Ordering::Acquire) {
            rt::sleep(Duration::from_millis(20)).await;
        }
        // Gone with its socket now, not when the reset reaches it.
        recv.abort();
    });
    let sent = peer.join().expect("peer");
    assert!(
        sent < FLOOD / 3,
        "the peer wrote {sent} bytes of pings without reading a pong"
    );
}

/// A frame header is a claim, not bytes: one announcing a 4 EiB payload
/// (under a cap the caller lifted) allocates nothing up front, and the
/// socket fails cleanly when the peer goes away.
#[test]
fn websocket_frame_length_is_not_preallocated() {
    let (listener, port) = listen();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        let mut frame = vec![0x82, 127];
        frame.extend_from_slice(&(1u64 << 62).to_be_bytes());
        frame.extend_from_slice(b"some");
        conn.write_all(&frame).expect("frame");
        std::thread::sleep(Duration::from_millis(100));
    });
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .max_ws_message(u64::MAX)
        .build()
        .expect("client");
    rt::run(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await
            .expect("upgrade");
        let r = ws.recv().await;
        assert!(matches!(r, Err(NetError::Protocol(_))), "{r:?}");
    });
}

/// One masked client frame as a test peer reads it: `(first byte, payload)`.
fn client_frame(conn: &mut Wire) -> Option<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    conn.read_exact(&mut hdr).ok()?;
    let len = match hdr[1] & 0x7f {
        126 => {
            let mut x = [0u8; 2];
            conn.read_exact(&mut x).ok()?;
            usize::from(u16::from_be_bytes(x))
        }
        127 => {
            let mut x = [0u8; 8];
            conn.read_exact(&mut x).ok()?;
            usize::try_from(u64::from_be_bytes(x)).ok()?
        }
        n => usize::from(n),
    };
    let mut mask = [0u8; 4];
    conn.read_exact(&mut mask).ok()?;
    let mut payload = vec![0u8; len];
    conn.read_exact(&mut payload).ok()?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Some((hdr[0], payload))
}

async fn upgraded(c: &Client, port: u16) -> crate::WsConnection {
    c.connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
        .await
        .expect("upgrade")
}

/// An upgrade nobody answers fails within the connect budget, `idle`
/// unset: the `101` is part of the connect phase.
#[test]
fn websocket_upgrade_is_bounded_by_the_connect_deadline() {
    let port = loopback_server(|mut conn| {
        let _ = conn.head();
        std::thread::sleep(Duration::from_secs(5));
    });
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .connect_timeout(Duration::from_millis(300))
        .build()
        .expect("client");
    rt::run(async {
        let t = Instant::now();
        let r = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/")))
            .await;
        assert_eq!(r.err(), Some(NetError::timeout(TimeoutPhase::Connect)));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    });
}

/// The peer's close is echoed before `recv` reports it, while the caller
/// still holds the socket (not only when it is dropped).
#[test]
fn websocket_close_echo_leaves_before_the_close_is_reported() {
    let (listener, port) = listen();
    let peer = std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        conn.write_all(&[0x88, 2, 0x0f, 0xa0]).expect("close 4000");
        conn.stream()
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        client_frame(&mut conn)
    });
    let c = native();
    rt::run(async {
        let ws = upgraded(&c, port).await;
        let r = ws.recv().await;
        assert!(
            matches!(r, Ok(crate::ws::WsMessage::Close(Some((4000, _))))),
            "{r:?}"
        );
        let echo = peer.join().expect("peer");
        assert_eq!(echo, Some((0x88, vec![0x0f, 0xa0])), "the echo, in time");
        drop(ws);
    });
}

/// Two readers: the one that registered with the socket last is
/// cancelled, and the other still gets the next message.
#[test]
fn websocket_cancelled_reader_hands_its_turn_on() {
    use crate::ws::WsMessage;
    let (listener, port) = listen();
    let (go, gone) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        gone.recv().expect("go");
        conn.write_all(&[0x81, 2, 0x68, 0x69]).expect("frame");
        std::thread::sleep(Duration::from_secs(3));
    });
    let c = native();
    rt::run(async {
        let ws = Arc::new(upgraded(&c, port).await);
        let first = rt::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.recv().await }
        });
        while ws.inner.waiting() == 0 {
            rt::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            rt::timeout(Duration::from_millis(50), ws.recv())
                .await
                .is_err()
        );
        go.send(()).expect("go");
        let r = rt::timeout(Duration::from_secs(2), first)
            .await
            .expect("the first reader was woken");
        assert!(
            matches!(r, Ok(WsMessage::Text(ref t)) if &t[..] == b"hi"),
            "{r:?}"
        );
    });
}

/// A send blocked on a peer that does not read arms the liveness probe:
/// a `recv` that was already parked (without a timer) wakes to arm one,
/// and fails when the probe goes unanswered.
#[test]
fn websocket_probe_armed_by_a_blocked_send_wakes_the_receiver() {
    use crate::ws::WsMessage;
    let (listener, port) = listen();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        std::thread::sleep(Duration::from_secs(5));
        drop(conn);
    });
    let c = native();
    rt::run(async {
        let ws = Arc::new(upgraded(&c, port).await);
        let recv = rt::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.recv().await }
        });
        while ws.inner.waiting() == 0 {
            rt::sleep(Duration::from_millis(5)).await;
        }
        ws.inner.quiet(Duration::from_millis(200)).expect("uptime");
        let send = rt::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.send(WsMessage::binary(vec![7u8; 64 << 20])).await }
        });
        let t = Instant::now();
        let r = rt::timeout(Duration::from_secs(2), recv)
            .await
            .expect("woken by the probe");
        assert_eq!(r.err(), Some(NetError::timeout(TimeoutPhase::Idle)));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        let _ = send.await;
    });
}

/// A large message is written a window at a time (the queue never holds
/// the whole frame), a send cancelled mid-frame still completes its frame,
/// and the next message follows it intact.
#[test]
fn websocket_send_is_written_a_window_at_a_time() {
    use crate::ws::WsMessage;
    const BIG: usize = 16 << 20;
    let (listener, port) = listen();
    let (go, gone) = std::sync::mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        gone.recv().expect("go");
        let big = client_frame(&mut conn).expect("big frame");
        let small = client_frame(&mut conn).expect("small frame");
        (big.0, big.1.len(), big.1.iter().all(|&b| b == 3), small)
    });
    let c = native();
    rt::run(async {
        let ws = upgraded(&c, port).await;
        let blocked = rt::timeout(
            Duration::from_millis(200),
            ws.send(WsMessage::binary(vec![3u8; BIG])),
        )
        .await;
        assert!(blocked.is_err(), "the peer is not reading yet");
        let queued = ws.inner.backlog();
        assert!(
            queued <= 2 * super::stream::WRITE_WINDOW,
            "{queued} bytes queued for a {BIG}-byte message"
        );
        go.send(()).expect("go");
        ws.send(WsMessage::text("after")).await.expect("send");
        let (head, len, intact, small) = peer.join().expect("peer");
        assert_eq!((head, len, intact), (0x82, BIG, true));
        assert_eq!(small, (0x81, b"after".to_vec()));
    });
}

/// `close` holds what arrives before the peer's close for `recv`, up to
/// the message cap: a peer that keeps sending data instead fails it.
#[test]
fn websocket_close_reads_ahead_within_the_message_cap() {
    let (listener, port) = listen();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        let mut frame = vec![0x82, 100];
        frame.extend_from_slice(&[1u8; 100]);
        for _ in 0..50 {
            if conn.write_all(&frame).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    });
    let c = Client::builder()
        .proxy(crate::ProxyOptions::None)
        .max_ws_message(1_000)
        .build()
        .expect("client");
    rt::run(async {
        let ws = upgraded(&c, port).await;
        let t = Instant::now();
        let r = ws.close(1000, "").await;
        assert_eq!(r, Err(NetError::BodyLimit(1_000)));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    });
}

/// A continuation with no message open fails at its header, not once its
/// (claimed) payload has arrived.
#[test]
fn websocket_fragment_sequencing_fails_at_the_header() {
    let (listener, port) = listen();
    std::thread::spawn(move || {
        let mut conn = Wire::new(listener.accept().expect("accept").0);
        accept_ws(&mut conn);
        conn.write_all(&[0x80, 126, 0x10, 0x00, 1, 2, 3])
            .expect("frame");
        std::thread::sleep(Duration::from_secs(3));
    });
    let c = native();
    rt::run(async {
        let ws = upgraded(&c, port).await;
        let t = Instant::now();
        let r = ws.recv().await;
        assert!(
            matches!(&r, Err(NetError::Protocol(m)) if m.contains("continuation")),
            "{r:?}"
        );
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    });
}

#[test]
#[ignore = "network"]
fn live_native_tls_direct() {
    let c = native();
    rt::run(async {
        let t = Instant::now();
        let r = c
            .send(Request::get("https://example.com/"))
            .await
            .expect("GET");
        eprintln!("[{:?}] {} {:?}", t.elapsed(), r.status, r.version());
        assert!(r.text().await.expect("body").contains("Example Domain"));
    });
}

/// Chain and name validation (off the async lane) still reject bad servers.
#[test]
#[ignore = "network"]
fn live_native_rejects_bad_certificates() {
    let c = native();
    rt::run(async {
        for url in [
            "https://expired.badssl.com/",
            "https://wrong.host.badssl.com/",
            "https://self-signed.badssl.com/",
        ] {
            let r = c.send(Request::get(url)).await;
            eprintln!("{url}: {r:?}");
            assert!(matches!(r, Err(NetError::Tls(_))), "{url}: {r:?}");
        }
    });
}

/// A pooled h2 connection quiet for a while serves the next request at
/// once (no probe: only doubt, not quiet, costs a round trip).
#[test]
#[ignore = "network"]
fn live_native_h2_reuse_after_quiet() {
    let c = Client::builder()
        .http_version(crate::HttpVersionPref::Http2)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    rt::run(async {
        let url = "https://www.google.com/robots.txt";
        for gap in [0, 0, 11] {
            rt::sleep(Duration::from_secs(gap)).await;
            let t = Instant::now();
            let r = c.send(Request::get(url)).await.expect("GET");
            assert_eq!(r.version(), Some(crate::Version::HTTP_2));
            assert!(!r.bytes().await.expect("body").is_empty());
            eprintln!("after {gap} s quiet: {:?}", t.elapsed());
        }
    });
}

/// HTTP/2 over ALPN, multiplexed: one connection serves concurrent requests.
#[test]
#[ignore = "network"]
fn live_native_h2_multiplexed() {
    let c = Client::builder()
        .http_version(crate::HttpVersionPref::Http2)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    rt::run(async {
        let r = c
            .send(Request::get("https://www.google.com/"))
            .await
            .expect("GET");
        eprintln!("google {} {:?}", r.status, r.version());
        assert_eq!(r.version(), Some(crate::Version::HTTP_2));
        assert!(!r.bytes().await.expect("body").is_empty());
        let joins: Vec<_> = (0..16)
            .map(|i| {
                let c = c.clone();
                rt::spawn(async move {
                    let r = c
                        .send(Request::get(format!(
                            "https://www.google.com/robots.txt?{i}"
                        )))
                        .await
                        .expect("parallel");
                    assert_eq!(r.version(), Some(crate::Version::HTTP_2));
                    r.text().await.expect("body").len()
                })
            })
            .collect();
        for j in joins {
            assert!(j.await > 0);
        }
        let r = c
            .send(Request::post("https://httpbin.org/post").body("h2 body"))
            .await
            .expect("POST");
        eprintln!("httpbin {} {:?}", r.status, r.version());
        assert!(r.text().await.expect("body").contains("h2 body"));
    });
}

/// HTTP/3 through the whole Winsock stack (UDP send offload included)
/// against public servers: a GET and a 1 MiB POST each, over QUIC. The
/// status may be anything (most refuse a POST to `/`); the transport must
/// carry the body. `NET_H3_INTEROP=host,...` overrides the list.
/// `LiteSpeed`'s path reorders a few packets per window: before the
/// reordering threshold adapted, every reorder halved the window and the
/// 1 MiB POST did not finish in 20 s.
#[test]
#[ignore = "network: public HTTP/3 servers"]
fn live_native_h3_upload_interop() {
    let list = std::env::var("NET_H3_INTEROP").unwrap_or_else(|_| {
        "cloudflare-quic.com,www.google.com,www.facebook.com,quic.nginx.org,h2o.examp1e.net,caddyserver.com,www.litespeedtech.com".into()
    });
    let c = Client::builder()
        .http_version(crate::HttpVersionPref::Http3)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("client");
    let mut failed = Vec::new();
    rt::run(async {
        for host in list.split(',') {
            let url = format!("https://{host}/");
            let get = c.send(Request::get(&url)).await;
            let post = c.send(Request::post(&url).body(vec![b'x'; 1 << 20])).await;
            match (get, post) {
                (Ok(g), Ok(p)) => {
                    let (gv, pv, ps) = (g.version(), p.version(), p.status);
                    let _ = p.bytes().await;
                    eprintln!("{host}: GET {} {gv:?}, POST 1 MiB {ps} {pv:?}", g.status);
                    if pv != Some(crate::Version::HTTP_3) {
                        failed.push(host.to_owned());
                    }
                }
                (g, p) => {
                    eprintln!("{host}: GET {:?} / POST {:?}", g.err(), p.err());
                    failed.push(host.to_owned());
                }
            }
        }
    });
    assert!(failed.is_empty(), "not over HTTP/3: {failed:?}");
}
