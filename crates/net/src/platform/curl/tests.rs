//! The libcurl backend against loopback servers written here (`std::net`,
//! one thread per connection). Each test skips when the host has no
//! usable libcurl.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use crate::error::{NetError, TimeoutPhase};
use crate::{Client, ClientOptions, Request};

/// A parsed request head (and its body, if it had a length).
#[derive(Debug, Clone, Default)]
struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_req(r: &mut BufReader<TcpStream>) -> Option<Req> {
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let mut req = Req {
        method: parts.next()?.to_owned(),
        path: parts.next()?.to_owned(),
        ..Req::default()
    };
    loop {
        line.clear();
        r.read_line(&mut line).ok()?;
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        let (n, v) = l.split_once(':')?;
        req.headers.push((n.trim().to_owned(), v.trim().to_owned()));
    }
    if let Some(len) = req
        .header("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        req.body = vec![0; len];
        r.read_exact(&mut req.body).ok()?;
    }
    Some(req)
}

/// A loopback server: `handle` runs per connection on its own thread.
fn serve(handle: impl Fn(BufReader<TcpStream>) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handle = std::sync::Arc::new(handle);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            let handle = std::sync::Arc::clone(&handle);
            std::thread::spawn(move || handle(BufReader::new(conn)));
        }
    });
    port
}

/// A server answering every request on a connection with `respond`.
fn http(respond: impl Fn(&Req, &mut TcpStream) + Send + Sync + 'static) -> u16 {
    serve(move |mut r| {
        while let Some(req) = read_req(&mut r) {
            respond(&req, r.get_mut());
        }
    })
}

fn client(o: ClientOptions) -> Option<Client> {
    if super::ffi::api().is_err() {
        return None; // no usable libcurl on this host
    }
    Some(o.build().expect("client"))
}

fn url(port: u16, path: &str) -> String {
    format!("http://127.0.0.1:{port}{path}")
}

fn run<F: Future>(f: F) -> F::Output {
    crate::rtx::run(f)
}

#[test]
fn get_text_and_headers() {
    let port = http(|req, w| {
        let body = format!("{} {}", req.method, req.path);
        let _ = write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-A: b\r\n\r\n{body}",
            body.len()
        );
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let resp = c
            .send(Request::get(url(port, "/p?q=1")))
            .await
            .expect("send");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.headers.get("x-a").unwrap(), "b");
        assert_eq!(resp.version(), Some(crate::http::Version::Http11));
        assert_eq!(&*resp.text().await.expect("text"), "GET /p?q=1");
        // A second request reuses the pooled connection.
        let resp = c
            .send(Request::get(url(port, "/again")))
            .await
            .expect("send");
        assert_eq!(&*resp.text().await.expect("text"), "GET /again");
    });
}

#[test]
fn post_bodies_and_empty_lengths() {
    let port = http(|req, w| {
        let body = format!(
            "{} {} {}",
            req.method,
            req.header("content-length").unwrap_or("-"),
            String::from_utf8_lossy(&req.body)
        );
        let _ = write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let r = c
            .send(Request::post(url(port, "/")).body("hi"))
            .await
            .expect("send");
        assert_eq!(&*r.text().await.expect("text"), "POST 2 hi");
        let r = c.send(Request::post(url(port, "/"))).await.expect("send");
        assert_eq!(&*r.text().await.expect("text"), "POST 0 ");
        let big = vec![b'x'; 5000];
        let r = c
            .send(Request::new(crate::http::Method::PUT, url(port, "/")).body(big))
            .await
            .expect("send");
        assert!(r.text().await.expect("text").starts_with("PUT 5000 xxx"));
    });
}

#[test]
fn a_chunked_body_streams_before_the_body_ends() {
    let (got_tx, got_rx) = mpsc::channel::<()>();
    let got_rx = std::sync::Mutex::new(got_rx);
    let port = http(move |_, w| {
        let _ = w.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        let chunk = |w: &mut TcpStream, data: &[u8]| {
            let _ = write!(w, "{:x}\r\n", data.len());
            let _ = w.write_all(data);
            let _ = w.write_all(b"\r\n");
        };
        chunk(w, b"id: 1\ndata: one\n\n");
        let _ = w.flush();
        // The client must see the first event while the body is still open.
        let _ = got_rx
            .lock()
            .expect("lock")
            .recv_timeout(Duration::from_secs(10));
        chunk(w, b"data: t\ndata:");
        chunk(w, b" wo\n\n");
        let _ = w.write_all(b"0\r\n\r\n");
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let resp = c
            .send(Request::get(url(port, "/events")))
            .await
            .expect("send");
        let mut body = resp.body;
        let one = body.next_chunk().await.expect("a chunk").expect("ok");
        assert_eq!(&one[..], b"id: 1\ndata: one\n\n");
        got_tx.send(()).expect("signal");
        let mut tail = Vec::new();
        while let Some(c) = body.next_chunk().await {
            tail.extend_from_slice(&c.expect("ok"));
        }
        assert_eq!(tail, b"data: t\ndata: wo\n\n");
    });
}

#[test]
fn redirects_keep_credentials_on_their_origin() {
    let other = http(|req, w| {
        let body = format!(
            "{} auth={}",
            req.path,
            req.header("authorization").unwrap_or("none")
        );
        let _ = write!(
            w,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    });
    let port = http(move |req, w| match req.path.as_str() {
        "/same" => {
            let _ = w.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /here\r\nContent-Length: 3\r\n\r\nabc",
            );
        }
        "/cross" => {
            let _ = write!(
                w,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{other}/there\r\nContent-Length: 0\r\n\r\n"
            );
        }
        "/loop" => {
            let _ =
                w.write_all(b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n");
        }
        p => {
            let body = format!(
                "{p} {} auth={}",
                req.method,
                req.header("authorization").unwrap_or("none")
            );
            let _ = write!(
                w,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let get = |path: &str| {
            Request::post(url(port, path))
                .body("x")
                .header("authorization", "Bearer s")
                .expect("header")
        };
        let r = c.send(get("/same")).await.expect("send");
        assert_eq!(r.status, 200);
        assert_eq!(&*r.text().await.expect("text"), "/here GET auth=Bearer s");
        let r = c.send(get("/cross")).await.expect("send");
        assert_eq!(&*r.text().await.expect("text"), "/there auth=none");
        let err = c.send(get("/loop")).await.expect_err("loop");
        assert!(matches!(err, NetError::TooManyRedirects), "{err:?}");
    });
}

#[test]
fn large_body_under_backpressure_arrives_intact() {
    const LEN: usize = 8 << 20;
    let port = http(|_, w| {
        let _ = write!(w, "HTTP/1.1 200 OK\r\nContent-Length: {LEN}\r\n\r\n");
        let block: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
        for _ in 0..LEN / block.len() {
            if w.write_all(&block).is_err() {
                return;
            }
        }
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let mut resp = c.send(Request::get(url(port, "/big"))).await.expect("send");
        let mut seen = 0usize;
        let mut chunks = 0usize;
        while let Some(chunk) = resp.body.next_chunk().await {
            let chunk = chunk.expect("chunk");
            for (i, b) in chunk.iter().enumerate() {
                assert_eq!(*b, ((seen + i) % (64 * 1024) % 251) as u8);
            }
            seen += chunk.len();
            chunks += 1;
            resp.body.check();
            if chunks.is_multiple_of(16) {
                // A slow consumer: the window fills and the transfer pauses.
                crate::rtx::sleep_until(crate::rtx::now() + Duration::from_millis(2)).await;
            }
        }
        assert_eq!(seen, LEN);
    });
}

#[test]
fn dropping_the_body_cancels_the_transfer() {
    let (gone_tx, gone_rx) = mpsc::channel::<()>();
    let gone_tx = std::sync::Mutex::new(gone_tx);
    let port = http(move |_, w| {
        let _ = w.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        let chunk = [b'z'; 4096];
        loop {
            let ok = write!(w, "1000\r\n").is_ok()
                && w.write_all(&chunk).is_ok()
                && w.write_all(b"\r\n").is_ok();
            if !ok {
                let _ = gone_tx.lock().expect("lock").send(());
                return;
            }
        }
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    run(async {
        let mut resp = c
            .send(Request::get(url(port, "/endless")))
            .await
            .expect("send");
        assert!(resp.body.next_chunk().await.expect("chunk").is_ok());
        drop(resp);
    });
    gone_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("server saw the connection close");
}

#[test]
fn total_timeout_fails_a_stalled_head() {
    let port = serve(|mut r| {
        let _ = read_req(&mut r);
        std::thread::sleep(Duration::from_secs(5));
    });
    let Some(c) = client(ClientOptions::new().timeout(Duration::from_millis(300))) else {
        return;
    };
    let err = run(c.send(Request::get(url(port, "/")))).expect_err("timeout");
    assert!(
        matches!(
            err,
            NetError::Timeout {
                phase: TimeoutPhase::Total
            }
        ),
        "{err:?}"
    );
}

#[test]
fn idle_timeout_fails_a_stalled_body() {
    let port = serve(|mut r| {
        let _ = read_req(&mut r);
        let _ = r
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab");
        std::thread::sleep(Duration::from_secs(6));
    });
    let Some(c) = client(ClientOptions::new().idle_timeout(Duration::from_secs(1))) else {
        return;
    };
    let err = run(async {
        let resp = c.send(Request::get(url(port, "/"))).await.expect("head");
        resp.bytes().await.expect_err("stalls")
    });
    assert!(
        matches!(
            err,
            NetError::Timeout {
                phase: TimeoutPhase::Idle
            }
        ),
        "{err:?}"
    );
}

#[test]
fn refused_connection_is_a_connect_error() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr").port()
    };
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    let err = run(c.send(Request::get(url(port, "/")))).expect_err("refused");
    assert!(matches!(err, NetError::Connect(_)), "{err:?}");
}

#[test]
fn oversized_head_is_a_protocol_error() {
    let port = http(|_, w| {
        let _ = w.write_all(b"HTTP/1.1 200 OK\r\n");
        let line = format!("X-Pad: {}\r\n", "p".repeat(1000));
        for _ in 0..300 {
            if w.write_all(line.as_bytes()).is_err() {
                return;
            }
        }
        let _ = w.write_all(b"Content-Length: 0\r\n\r\n");
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    let err = run(c.send(Request::get(url(port, "/")))).expect_err("too big");
    assert!(matches!(err, NetError::Protocol(_)), "{err:?}");
}
