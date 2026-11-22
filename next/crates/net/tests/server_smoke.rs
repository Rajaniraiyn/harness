//! Verifies the loopback test server itself with plain std sockets (and rustls for TLS),
//! independent of net's client.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
#[cfg(net_test_tls)]
use std::sync::Arc;
use std::time::Duration;

#[cfg(net_test_tls)]
use rustls::pki_types::{CertificateDer, ServerName};
use support::server;

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn connect() -> TcpStream {
    let server = server::start();
    assert!(
        server.url("/").starts_with("http://127.0.0.1:"),
        "plaintext origin"
    );
    let s = TcpStream::connect(server.addr()).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    s
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n")
}

fn line(r: &mut impl BufRead) -> String {
    let mut s = String::new();
    r.read_line(&mut s).expect("read line");
    s.trim_end().to_owned()
}

/// Read a status line and headers.
fn read_head(r: &mut impl BufRead) -> (u16, Vec<(String, String)>) {
    let status = line(r)
        .split(' ')
        .nth(1)
        .expect("status")
        .parse()
        .expect("status code");
    let mut headers = Vec::new();
    loop {
        let l = line(r);
        if l.is_empty() {
            return (status, headers);
        }
        let (k, v) = l.split_once(':').expect("header");
        headers.push((k.to_owned(), v.trim().to_owned()));
    }
}

/// Read one response, decoding `Content-Length` or chunked framing.
fn read_response(r: &mut impl BufRead) -> Response {
    let (status, headers) = read_head(r);
    let mut res = Response {
        status,
        headers,
        body: Vec::new(),
    };
    if res.header("transfer-encoding") == Some("chunked") {
        loop {
            let size = usize::from_str_radix(&line(r), 16).expect("chunk size");
            let start = res.body.len();
            res.body.resize(start + size, 0);
            r.read_exact(&mut res.body[start..]).expect("chunk");
            assert_eq!(line(r), "", "CRLF after the chunk");
            if size == 0 {
                break;
            }
        }
    } else if let Some(len) = res.header("content-length") {
        res.body.resize(len.parse().expect("length"), 0);
        r.read_exact(&mut res.body).expect("body");
    }
    res
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| u8::try_from(i % 251).expect("below 251"))
        .collect()
}

#[test]
fn small_keep_alive_reuses_the_connection() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    let path = "/small?tag=keepalive";
    for _ in 0..2 {
        s.write_all(get(path).as_bytes()).expect("write");
        let res = read_response(&mut r);
        assert_eq!(
            (res.status, res.body.as_slice()),
            (200, &b"hello, world\n"[..])
        );
    }
    let seen = server::start().seen(path);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].conn, seen[1].conn);
    assert_eq!((seen[0].method.as_str(), seen[0].body_len), ("GET", 0));
    assert_eq!(seen[0].header("HOST"), Some("localhost"));
    assert!(server::start().seen("/small?tag=other").is_empty());
}

#[test]
fn bytes_chunked_decodes_to_the_pattern() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    s.write_all(get("/bytes?n=10000&chunked=1&tag=chunked").as_bytes())
        .expect("write");
    let res = read_response(&mut r);
    assert_eq!(res.header("transfer-encoding"), Some("chunked"));
    assert_eq!(res.body, pattern(10_000));
    s.write_all(get("/bytes?n=300&tag=chunked").as_bytes())
        .expect("write");
    let res = read_response(&mut r);
    assert_eq!(res.header("content-length"), Some("300"));
    assert_eq!(res.body, pattern(300));
}

#[test]
fn echo_returns_body_and_authorization() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    let req = "POST /echo?tag=echo HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nContent-Type: text/x-a\r\nContent-Length: 3\r\n\r\nabc";
    s.write_all(req.as_bytes()).expect("write");
    let res = read_response(&mut r);
    assert_eq!(res.body, b"abc");
    assert_eq!(res.header("x-seen-authorization"), Some("Bearer t"));
    assert_eq!(res.header("content-type"), Some("text/x-a"));
    assert_eq!(server::start().seen("/echo?tag=echo")[0].body_len, 3);
}

#[test]
fn sse_sends_the_requested_events() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    s.write_all(get("/sse?n=5&gap_ms=1&size=4&tag=sse").as_bytes())
        .expect("write");
    let res = read_response(&mut r);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    let body = String::from_utf8(res.body).expect("utf-8");
    let events: Vec<_> = body.split("\n\n").filter(|e| !e.is_empty()).collect();
    assert_eq!(events.len(), 5);
    assert_eq!(events[0], "data: 0 xxxx");
    assert_eq!(events[4], "data: 4 xxxx");
}

#[test]
fn short_body_closes_early() {
    let mut s = connect();
    s.write_all(get("/short?declared=100&sent=10&tag=short").as_bytes())
        .expect("write");
    let mut all = Vec::new();
    s.read_to_end(&mut all).expect("read to close");
    let text = String::from_utf8_lossy(&all);
    let (head, body) = text.split_once("\r\n\r\n").expect("head");
    assert!(head.contains("Content-Length: 100"));
    assert_eq!(body.len(), 10);
}

#[test]
fn redirect_chains_and_cross_origin() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    s.write_all(get("/redirect?to=/echo&status=307&hops=2&tag=redir").as_bytes())
        .expect("write");
    let res = read_response(&mut r);
    assert_eq!(res.status, 307);
    let next = res.header("location").expect("location").to_owned();
    assert_eq!(next, "/redirect?tag=redir&to=/echo&status=307&hops=1");
    s.write_all(get(&next).as_bytes()).expect("write");
    let res = read_response(&mut r);
    assert_eq!((res.status, res.header("location")), (307, Some("/echo")));
    s.write_all(get("/redirect?cross=1&to=/small&tag=redir").as_bytes())
        .expect("write");
    let res = read_response(&mut r);
    assert_eq!(
        res.header("location"),
        Some(server::start().alt_url("/small").as_str())
    );
    assert_eq!(server::start().seen("/redirect?tag=redir").len(), 3);
}

#[test]
fn connection_close_is_echoed_and_honoured() {
    let mut s = connect();
    s.write_all(b"GET /small?tag=close HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut all = String::new();
    s.read_to_string(&mut all).expect("read to close");
    assert!(all.contains("Connection: close"));
    assert!(all.ends_with("hello, world\n"));
}

fn masked(first: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [1u8, 2, 3, 4];
    let mut f = vec![first, 0x80 | u8::try_from(payload.len()).expect("short")];
    f.extend_from_slice(&mask);
    f.extend(payload.iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));
    f
}

#[test]
fn ws_echoes_frames_and_closes() {
    let mut s = connect();
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    let req = "GET /ws?tag=ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    s.write_all(req.as_bytes()).expect("write");
    let (status, headers) = read_head(&mut r);
    assert_eq!(status, 101);
    let accept = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-accept"));
    assert_eq!(
        accept.map(|(_, v)| v.as_str()),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
    );

    s.write_all(&masked(0x81, b"hi")).expect("write");
    let mut f = [0u8; 4];
    r.read_exact(&mut f).expect("frame");
    assert_eq!(&f, b"\x81\x02hi");

    // A fragmented text message is reassembled before the echo.
    s.write_all(&[masked(0x01, b"he"), masked(0x80, b"llo")].concat())
        .expect("write");
    let mut f = [0u8; 7];
    r.read_exact(&mut f).expect("frame");
    assert_eq!(&f, b"\x81\x05hello");

    s.write_all(&masked(0x89, b"p")).expect("write");
    let mut f = [0u8; 3];
    r.read_exact(&mut f).expect("frame");
    assert_eq!(&f, b"\x8a\x01p");

    s.write_all(&masked(0x88, &[0x03, 0xe8])).expect("write");
    let mut f = [0u8; 4];
    r.read_exact(&mut f).expect("frame");
    assert_eq!(&f, b"\x88\x02\x03\xe8");
    assert_eq!(
        r.read(&mut [0u8; 1]).expect("eof"),
        0,
        "server closes after the close frame"
    );
}

#[test]
#[cfg(net_test_tls)]
fn tls_serves_small_to_a_client_trusting_the_cert() {
    let server = server::start();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(server.cert_der().to_vec()))
        .expect("trust cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("localhost").expect("server name");
    let conn = rustls::ClientConnection::new(Arc::new(config), name).expect("client connection");
    let tcp = TcpStream::connect(server.tls_addr()).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let path = "/small?tag=tls";
    tls.write_all(get(path).as_bytes()).expect("write");
    let res = read_response(&mut BufReader::new(&mut tls));
    assert_eq!(
        (res.status, res.body.as_slice()),
        (200, &b"hello, world\n"[..])
    );
    assert_eq!(server.seen(path).len(), 1);
    assert!(server.tls_url(path).starts_with("https://"));
}
