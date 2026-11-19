//! Native transport over loopback: framing, keep-alive reuse, redirects,
//! timeouts and cancellation through the public `Client` API.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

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
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepts);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            let h = Arc::clone(&handler);
            std::thread::spawn(move || serve(conn, &h));
        }
    });
    (port, accepts)
}

fn serve(mut conn: TcpStream, handler: &Handler) {
    let mut buf = Vec::new();
    loop {
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0u8; 4096];
            match conn.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .unwrap_or(0);
        while buf.len() < end + len {
            let mut chunk = [0u8; 4096];
            match conn.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let mut parts = head.split(' ');
        let seen = Seen {
            method: parts.next().unwrap_or("").to_owned(),
            path: parts.next().unwrap_or("").to_owned(),
            body: buf[end..end + len].to_vec(),
            head: head.clone(),
        };
        buf.drain(..end + len);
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
                    .header("x-keep", "yes"),
            )
            .await
            .expect("cross");
        let echoed = r.text().await.expect("body").to_string();
        assert!(!echoed.contains("s3cret"), "{echoed}");
        assert!(echoed.contains("x-keep: yes"), "{echoed}");
    });
}

/// What a [`dropping_server`] connection does with its second request.
#[derive(Clone, Copy)]
enum Drop2 {
    /// Read it whole (the server may have acted on it), then close.
    AfterRequest,
    /// Read the head and a little of the body, then close (an upload cut).
    MidUpload,
    /// None: answer the first and close while the connection is parked.
    Parked,
}

/// Loopback server answering each connection's first request (kept
/// alive); the second goes as `drop2` says. Logs `METHOD path` of every
/// request it read (its side effects).
fn dropping_server(drop2: Drop2) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let log = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                for n in 0.. {
                    let mid = n == 1 && matches!(drop2, Drop2::MidUpload);
                    let Some((head, _)) =
                        read_one(&mut conn, &mut buf, if mid { 0 } else { usize::MAX })
                    else {
                        return;
                    };
                    let line = head.split(' ').take(2).collect::<Vec<_>>().join(" ");
                    log.lock().expect("log").push(line);
                    if n == 1 {
                        return; // dropped: no response
                    }
                    let _ = conn.write_all(&ok("x"));
                    if matches!(drop2, Drop2::Parked) {
                        std::thread::sleep(Duration::from_millis(50));
                        return;
                    }
                }
            });
        }
    });
    (port, log)
}

/// One request head and up to `max_body` of its `Content-Length` body.
fn read_one(conn: &mut TcpStream, buf: &mut Vec<u8>, max_body: usize) -> Option<(String, usize)> {
    let mut more = |buf: &mut Vec<u8>| {
        let mut chunk = [0u8; 4096];
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => false,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                true
            }
        }
    };
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if !more(buf) {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while buf.len() < end + len.min(max_body) {
        if !more(buf) {
            return None;
        }
    }
    buf.drain(..(end + len).min(buf.len()));
    Some((head, len))
}

/// A request is replayed on a fresh connection only when the server cannot
/// have acted on it: idempotent, or none of it went out (a connection the
/// server closed while parked is never written to). Counted server-side.
#[test]
fn replay_only_when_unprocessed() {
    let c = native();
    let upload = |url: String, len: usize| Request::post(url).body(vec![b'x'; len]);
    rt::run(async {
        // Read whole, then dropped: the POST is not repeated, the GET is.
        let (port, log) = dropping_server(Drop2::AfterRequest);
        let base = format!("http://127.0.0.1:{port}");
        c.send(Request::get(format!("{base}/a")))
            .await
            .expect("first");
        let r = c.send(upload(format!("{base}/post"), 3)).await;
        assert!(r.is_err(), "{r:?}");
        c.send(Request::get(format!("{base}/b")))
            .await
            .expect("fresh");
        let r = c
            .send(Request::get(format!("{base}/get")))
            .await
            .expect("replayed");
        assert_eq!(r.status, 200);
        assert_eq!(
            *log.lock().expect("log"),
            ["GET /a", "POST /post", "GET /b", "GET /get", "GET /get"]
        );

        // Cut mid-upload after bytes went out: not repeated.
        let (port, log) = dropping_server(Drop2::MidUpload);
        let base = format!("http://127.0.0.1:{port}");
        c.send(Request::get(format!("{base}/a")))
            .await
            .expect("first");
        let r = c.send(upload(format!("{base}/up"), 8 << 20)).await;
        assert!(r.is_err(), "{r:?}");
        assert_eq!(*log.lock().expect("log"), ["GET /a", "POST /up"]);

        // Closed while parked (FIN before the send): a fresh connection,
        // the POST goes out once.
        let (port, log) = dropping_server(Drop2::Parked);
        let base = format!("http://127.0.0.1:{port}");
        c.send(Request::get(format!("{base}/a")))
            .await
            .expect("first");
        rt::sleep(Duration::from_millis(300)).await;
        let r = c.send(upload(format!("{base}/p"), 3)).await.expect("fresh");
        assert_eq!(r.status, 200);
        assert_eq!(*log.lock().expect("log"), ["GET /a", "POST /p"]);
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
        let mut body = r.into_body();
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
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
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
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut buf = Vec::new();
            let (head, _) = auth::read_request(&mut conn, &mut buf, |_| false).expect("upgrade");
            let key = head.field("sec-websocket-key").expect("key");
            let accept = super::ws::accept_key(key.as_bytes()).expect("sha1");
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            conn.write_all(reply.as_bytes()).expect("101");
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
            let crate::platform::PlatformWebSocket::Native(native_ws) = &ws.inner;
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
