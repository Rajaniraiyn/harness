//! The libcurl backend against loopback servers written here (`std::net`,
//! one thread per connection). Each test skips when the host has no
//! usable libcurl.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use crate::error::{NetError, TimeoutPhase};
use crate::{Client, ClientOptions, Request, WsMessage};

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

#[test]
fn stalled_websocket_upgrade_times_out_on_connect() {
    let port = serve(|mut r| {
        let _ = read_req(&mut r);
        std::thread::sleep(Duration::from_secs(5));
    });
    let Some(c) = client(ClientOptions::new().connect_timeout(Duration::from_millis(300))) else {
        return;
    };
    if super::ffi::api().is_ok_and(|a| a.ws_send.is_none()) {
        return;
    }
    let err =
        run(c.connect_ws(Request::get(format!("ws://127.0.0.1:{port}/ws")))).expect_err("stall");
    assert!(
        matches!(
            err,
            NetError::Timeout {
                phase: TimeoutPhase::Connect
            }
        ),
        "{err:?}"
    );
}

#[test]
fn websocket_echo_and_close() {
    let port = serve(|mut r| {
        let Some(req) = read_req(&mut r) else { return };
        let key = req
            .header("sec-websocket-key")
            .unwrap_or_default()
            .to_owned();
        let accept = ws_accept(&key);
        let w = r.get_mut();
        let _ = write!(
            w,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        while let Some((op, payload)) = read_frame(&mut r) {
            let w = r.get_mut();
            match op {
                0x8 => {
                    let _ = write_frame(w, 0x8, &payload);
                    return;
                }
                0x9 => {}
                _ => {
                    let _ = write_frame(w, op, &payload);
                }
            }
        }
    });
    let Some(c) = client(ClientOptions::new()) else {
        return;
    };
    if super::ffi::api().is_ok_and(|a| a.ws_send.is_none()) {
        return;
    }
    run(async {
        let ws = c
            .connect_ws(Request::get(format!("ws://127.0.0.1:{port}/ws")))
            .await
            .expect("upgrade");
        ws.send(WsMessage::text("hello")).await.expect("send");
        assert_eq!(ws.recv().await.expect("recv"), WsMessage::text("hello"));
        let big = vec![7u8; 100_000];
        ws.send(WsMessage::binary(big.clone())).await.expect("send");
        assert_eq!(ws.recv().await.expect("recv"), WsMessage::binary(big));
        ws.close(1000, "bye").await.expect("close");
    });
}

/// One client frame (masked): opcode and unmasked payload.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut h = [0u8; 2];
    r.read_exact(&mut h).ok()?;
    let mut len = u64::from(h[1] & 0x7f);
    if len == 126 {
        let mut b = [0u8; 2];
        r.read_exact(&mut b).ok()?;
        len = u64::from(u16::from_be_bytes(b));
    } else if len == 127 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        len = u64::from_be_bytes(b);
    }
    let mut mask = [0u8; 4];
    if h[1] & 0x80 != 0 {
        r.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; usize::try_from(len).ok()?];
    r.read_exact(&mut payload).ok()?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Some((h[0] & 0x0f, payload))
}

fn write_frame(w: &mut impl Write, op: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut head = vec![0x80 | op];
    match payload.len() {
        n @ 0..=125 => head.push(n as u8),
        n @ 126..=0xffff => {
            head.push(126);
            head.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            head.push(127);
            head.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    w.write_all(&head)?;
    w.write_all(payload)
}

/// `Sec-`WebSocket`-Accept` for `key` (RFC 6455 §4.2.2).
fn ws_accept(key: &str) -> String {
    let digest = sha1(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    base64(&digest)
}

#[expect(clippy::many_single_char_names, reason = "FIPS 180-4 names")]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn sha1_and_base64_match_rfc6455_example() {
    assert_eq!(
        ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}
