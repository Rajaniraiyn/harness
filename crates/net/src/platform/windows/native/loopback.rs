//! Native transport over loopback: framing, keep-alive reuse, redirects,
//! timeouts and cancellation through the public `Client` API.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::{Client, NetError, Request, TimeoutPhase, Transport};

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
        .windows_transport(Transport::Winsock)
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
            assert_eq!(r.version, Some(crate::Version::HTTP_11));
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
        .windows_transport(Transport::Winsock)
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
        .windows_transport(Transport::Winsock)
        .proxy(crate::ProxyOptions::None)
        .body_high_water(64 * 1024)
        .body_low_water(16 * 1024)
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
        eprintln!("[{:?}] {} {:?}", t.elapsed(), r.status, r.version);
        assert!(r.text().await.expect("body").contains("Example Domain"));
    });
}

/// HTTP/2 over ALPN, multiplexed: one connection serves concurrent requests.
#[test]
#[ignore = "network"]
fn live_native_h2_multiplexed() {
    for records in [crate::TlsRecords::Sspi, crate::TlsRecords::Bcrypt] {
        let c = Client::builder()
            .windows_transport(Transport::Winsock)
            .windows_tls_records(records)
            .http_version(crate::HttpVersionPref::Http2)
            .timeout(Duration::from_secs(20))
            .build()
            .expect("client");
        rt::run(async {
            let r = c
                .send(Request::get("https://www.google.com/"))
                .await
                .expect("GET");
            eprintln!("{records:?}: google {} {:?}", r.status, r.version);
            assert_eq!(r.version, Some(crate::Version::HTTP_2));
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
                        assert_eq!(r.version, Some(crate::Version::HTTP_2));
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
            eprintln!("{records:?}: httpbin {} {:?}", r.status, r.version);
            assert!(r.text().await.expect("body").contains("h2 body"));
        });
    }
}
