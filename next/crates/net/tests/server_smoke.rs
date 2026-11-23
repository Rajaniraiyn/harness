//! Verifies the loopback test server with std sockets, rustls, and the h2 client.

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
fn the_solo_origin_is_its_own_keep_alive_listener() {
    let server = server::start();
    let (solo, plain, alt) = (server.solo_url("/"), server.url("/"), server.alt_url("/"));
    assert!(solo != plain && solo != alt, "a listener of its own");
    let addr = solo
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix('/'))
        .expect("a plaintext origin");
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut r = BufReader::new(s.try_clone().expect("clone"));
    for _ in 0..2 {
        s.write_all(get("/small?tag=solo").as_bytes())
            .expect("write");
        assert_eq!(read_response(&mut r).status, 200);
    }
    let seen = server.seen("/small?tag=solo");
    assert_eq!(seen[0].conn, seen[1].conn);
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

#[cfg(net_test_tls)]
fn tls_config(server: &server::Server, alpn: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(server.cert_der().to_vec()))
        .expect("trust cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols.push(alpn.to_vec());
    Arc::new(config)
}

#[test]
#[cfg(net_test_tls)]
fn tls_serves_small_to_a_client_trusting_the_cert() {
    let server = server::start();
    let config = tls_config(server, b"http/1.1");
    let name = ServerName::try_from("localhost").expect("server name");
    let conn = rustls::ClientConnection::new(config, name).expect("client connection");
    let tcp = TcpStream::connect(server.tls_addr()).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let path = "/small?tag=tls";
    tls.write_all(get(path).as_bytes()).expect("write");
    let res = read_response(&mut BufReader::new(&mut tls));
    assert_eq!(tls.conn.alpn_protocol(), Some(&b"http/1.1"[..]));
    assert_eq!(
        (res.status, res.body.as_slice()),
        (200, &b"hello, world\n"[..])
    );
    assert_eq!(server.seen(path).len(), 1);
    assert!(server.tls_url(path).starts_with("https://"));
}

mod http2 {
    use std::future::{Future, poll_fn};
    use std::pin::Pin;
    use std::task::Poll;
    use std::time::Duration;

    use bytes::Bytes;
    use h2::client::{ResponseFuture, SendRequest};
    use h2::{Reason, RecvStream, SendStream};
    use http::{Request, Response, Version};
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::net::TcpStream;
    use tokio::task::JoinHandle;

    #[cfg(net_test_tls)]
    use super::tls_config;
    use super::{pattern, server};

    fn check(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), test)
                    .await
                    .expect("HTTP/2 smoke test deadline");
            });
    }

    struct Client {
        send: SendRequest<Bytes>,
        driver: JoinHandle<Result<(), h2::Error>>,
        /// The origin's URL for a path.
        url: fn(&str) -> String,
    }

    impl Client {
        /// Prior-knowledge HTTP/2 over plaintext.
        async fn h2c() -> Self {
            let url = server::start().h2c_url("");
            let authority = url.strip_prefix("http://").expect("plaintext origin");
            let tcp = TcpStream::connect(authority).await.expect("TCP");
            Self::handshake(tcp, |path| server::start().h2c_url(path)).await
        }

        /// HTTP/2 negotiated over TLS (ALPN).
        #[cfg(net_test_tls)]
        async fn tls() -> Self {
            let server = server::start();
            let tcp = TcpStream::connect(server.tls_addr()).await.expect("TCP");
            let config = tls_config(server, b"h2");
            let name = rustls::pki_types::ServerName::try_from("localhost").expect("name");
            let tls = tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await
                .expect("TLS");
            assert_eq!(
                tls.get_ref().1.alpn_protocol(),
                Some(&b"h2"[..]),
                "TLS selected HTTP/2"
            );
            Self::handshake(tls, |path| server::start().tls_url(path)).await
        }

        async fn handshake(
            io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
            url: fn(&str) -> String,
        ) -> Self {
            let (send, conn) = h2::client::handshake(io).await.expect("h2 handshake");
            Self {
                send,
                driver: tokio::spawn(conn),
                url,
            }
        }

        async fn start(&mut self, request: Request<Bytes>) -> (ResponseFuture, SendStream<Bytes>) {
            poll_fn(|cx| self.send.poll_ready(cx)).await.expect("ready");
            let (parts, body) = request.into_parts();
            let end = body.is_empty();
            let (response, mut send) = self
                .send
                .send_request(Request::from_parts(parts, ()), end)
                .expect("request");
            if !end {
                send.send_data(body, true).expect("upload");
            }
            (response, send)
        }

        async fn get(&mut self, path: &str) -> (ResponseFuture, SendStream<Bytes>) {
            self.start(
                Request::get((self.url)(path))
                    .version(Version::HTTP_2)
                    .body(Bytes::new())
                    .expect("request"),
            )
            .await
        }

        async fn response(&mut self, path: &str) -> Response<RecvStream> {
            self.get(path).await.0.await.expect("head")
        }
    }

    async fn read_body(mut stream: RecvStream) -> Result<Vec<u8>, h2::Error> {
        let mut body = Vec::new();
        while let Some(data) = stream.data().await {
            let data = data?;
            stream.flow_control().release_capacity(data.len())?;
            body.extend_from_slice(&data);
        }
        Ok(body)
    }

    #[test]
    fn small_bytes_echo_and_connection_serials() {
        check(async {
            let mut client = Client::h2c().await;
            let small = "/small?tag=h2-serial";
            let bytes = "/bytes?n=150000&chunked=1&tag=h2-serial";
            let echo = "/echo?tag=h2-serial";
            let response = client.response(small).await;
            assert_eq!(response.version(), Version::HTTP_2);
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-length"], "13");
            assert_eq!(
                read_body(response.into_body()).await.expect("small"),
                b"hello, world\n"
            );

            let response = client.response(bytes).await;
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.headers()["content-type"],
                "application/octet-stream"
            );
            assert!(!response.headers().contains_key("transfer-encoding"));
            assert!(!response.headers().contains_key("content-length"));
            assert_eq!(
                read_body(response.into_body()).await.expect("bytes"),
                pattern(150_000)
            );

            let response = client.response("/bytes?n=300&tag=h2-fixed").await;
            assert_eq!(response.headers()["content-length"], "300");
            assert_eq!(
                read_body(response.into_body()).await.expect("bytes"),
                pattern(300)
            );

            let payload = pattern(90_000);
            let request = Request::post((client.url)(echo))
                .version(Version::HTTP_2)
                .header("authorization", "Bearer h2-fixture")
                .header("content-type", "text/x-test")
                .header("x-repeat", "first")
                .header("x-repeat", "second")
                .body(Bytes::copy_from_slice(&payload))
                .expect("request");
            let (response, _) = client.start(request).await;
            let response = response.await.expect("echo head");
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.headers()["x-seen-authorization"],
                "Bearer h2-fixture"
            );
            assert_eq!(response.headers()["content-type"], "text/x-test");
            assert_eq!(
                read_body(response.into_body()).await.expect("echo"),
                payload
            );

            let server = server::start();
            let (small, bytes, echo) = (
                &server.seen(small)[0],
                &server.seen(bytes)[0],
                &server.seen(echo)[0],
            );
            assert_eq!(small.conn, bytes.conn);
            assert_eq!(small.conn, echo.conn);
            assert_eq!(
                (echo.method.as_str(), echo.path.as_str(), echo.body_len),
                ("POST", "/echo?tag=h2-serial", 90_000)
            );
            assert_eq!(echo.header("Authorization"), Some("Bearer h2-fixture"));
            let repeated: Vec<_> = echo
                .headers
                .iter()
                .filter(|(name, _)| name == "x-repeat")
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(repeated, ["first", "second"]);

            let response = Client::h2c()
                .await
                .response("/small?tag=h2-other-conn")
                .await;
            assert_eq!(response.status(), 200);
            assert_ne!(small.conn, server.seen("/small?tag=h2-other-conn")[0].conn);
        });
    }

    #[test]
    fn sse_and_both_stalls_allow_concurrent_streams() {
        check(async {
            let mut client = Client::h2c().await;
            let silent = "/stall?tag=h2-silent";
            let headed = "/stall?head=1&tag=h2-headed";
            let sse = "/sse?n=3&gap_ms=1&size=2&tag=h2-sse";
            let (mut silent_head, mut silent_send) = client.get(silent).await;
            let (head, mut headed_send) = client.get(headed).await;
            let response = head.await.expect("stall head");
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-length"], "10");
            let mut stalled_body = response.into_body();
            let response = client.response(sse).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            assert_eq!(response.headers()["cache-control"], "no-cache");
            assert_eq!(
                read_body(response.into_body()).await.expect("events"),
                b"data: 0 xx\n\ndata: 1 xx\n\ndata: 2 xx\n\n"
            );

            let head_pending =
                poll_fn(|cx| Poll::Ready(Pin::new(&mut silent_head).poll(cx).is_pending())).await;
            let body_pending =
                poll_fn(|cx| Poll::Ready(stalled_body.poll_data(cx).is_pending())).await;
            assert!(head_pending, "silent head stays pending");
            assert!(body_pending, "headed stall has no body");
            let server = server::start();
            let serial = server.seen(sse)[0].conn;
            assert_eq!(server.seen(silent)[0].conn, serial);
            assert_eq!(server.seen(headed)[0].conn, serial);
            silent_send.send_reset(Reason::CANCEL);
            headed_send.send_reset(Reason::CANCEL);
            assert_eq!(
                client.response("/small?tag=h2-after-stall").await.status(),
                200
            );
            assert_eq!(server.seen("/small?tag=h2-after-stall")[0].conn, serial);
        });
    }

    #[test]
    fn short_and_long_bodies_fail_only_their_streams() {
        check(async {
            let mut client = Client::h2c().await;
            for path in [
                "/short?declared=40&sent=3&tag=h2-mismatch",
                "/long?declared=3&sent=40&tag=h2-mismatch",
            ] {
                let response = client.get(path).await.0;
                let error = match response.await {
                    Ok(response) => {
                        assert_eq!(response.status(), 200);
                        read_body(response.into_body())
                            .await
                            .expect_err("length mismatch")
                    }
                    Err(error) => error,
                };
                assert!(error.is_reset(), "{error}");
                assert_eq!(error.reason(), Some(Reason::PROTOCOL_ERROR));
            }
            assert_eq!(
                client
                    .response("/small?tag=h2-after-mismatch")
                    .await
                    .status(),
                200
            );
            let server = server::start();
            let serial = server.seen("/small?tag=h2-after-mismatch")[0].conn;
            assert_eq!(server.seen("/short?tag=h2-mismatch")[0].conn, serial);
            assert_eq!(server.seen("/long?tag=h2-mismatch")[0].conn, serial);
        });
    }

    #[test]
    fn redirects_missing_routes_and_websocket_over_h2() {
        check(async {
            let mut client = Client::h2c().await;
            let first = "/redirect?to=/echo%3Fkey%3Dvalue&status=307&hops=2&tag=h2-redirect";
            let response = client.response(first).await;
            assert_eq!(response.status(), 307);
            let next = response.headers()["location"].to_str().expect("location");
            assert_eq!(
                next,
                "/redirect?tag=h2-redirect&to=/echo%3Fkey%3Dvalue&status=307&hops=1"
            );
            let response = client.response(next).await;
            assert_eq!(response.status(), 307);
            assert_eq!(response.headers()["location"], "/echo?key=value");

            let response = client
                .response("/redirect?cross=1&to=/small&tag=h2-redirect")
                .await;
            assert_eq!(response.status(), 302);
            assert_eq!(
                response.headers()["location"].to_str().expect("location"),
                server::start().url("/small")
            );
            assert_eq!(server::start().seen("/redirect?tag=h2-redirect").len(), 3);

            for path in ["/ws?tag=h2-ws", "/missing?tag=h2-missing"] {
                let response = client.response(path).await;
                assert_eq!(response.status(), 404);
                assert_eq!(
                    read_body(response.into_body()).await.expect("404 body"),
                    b""
                );
                assert_eq!(server::start().seen(path).len(), 1);
            }
        });
    }

    #[test]
    fn close_sends_a_reply_then_goaway() {
        check(async {
            let mut client = Client::h2c().await;
            let response = client.response("/close?tag=h2-close").await;
            assert_eq!(response.status(), 200);
            assert!(!response.headers().contains_key("connection"));
            assert_eq!(
                read_body(response.into_body()).await.expect("closing"),
                b"closing\n"
            );

            let Client {
                mut send, driver, ..
            } = client;
            driver.await.expect("driver task").expect("graceful GOAWAY");
            let error = poll_fn(|cx| send.poll_ready(cx))
                .await
                .expect_err("connection closed");
            assert!(error.is_go_away() && error.is_remote(), "{error}");
            assert_eq!(error.reason(), Some(Reason::NO_ERROR));
            assert_eq!(server::start().seen("/close?tag=h2-close").len(), 1);
        });
    }

    #[cfg(net_test_tls)]
    #[test]
    fn tls_negotiates_http2_for_the_same_routes() {
        check(async {
            let mut client = Client::tls().await;
            let response = client.response("/small?tag=h2-tls").await;
            assert_eq!(response.version(), Version::HTTP_2);
            assert_eq!(
                read_body(response.into_body()).await.expect("body"),
                b"hello, world
"
            );
            assert_eq!(server::start().seen("/small?tag=h2-tls").len(), 1);
        });
    }
}

#[test]
fn a_stalled_request_reports_the_clients_departure() {
    let mut s = connect();
    s.write_all(get("/stall?tag=smoke-stall").as_bytes())
        .expect("write");
    // The request is on the server's log once it is read; the client leaves after that.
    while server::start().seen("/stall?tag=smoke-stall").is_empty() {
        std::thread::yield_now();
    }
    drop(s);
    assert_eq!(
        server::start().wait_disconnected("/stall?tag=smoke-stall"),
        1
    );
}

/// The bare WebSocket peer the transports' drop tests use completes the upgrade and reads frames.
#[test]
fn raw_ws_peer_upgrades_and_reads_a_frame() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
        .unwrap();
    let (_stream, mut reader) = server::raw_ws_accept(&listener);
    let mut head = BufReader::new(client.try_clone().unwrap());
    let mut line = String::new();
    head.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 101"), "{line}");
    // One masked, final text frame holding "a" (the all-zero mask leaves the payload as is).
    client.write_all(&[0x81, 0x81, 0, 0, 0, 0, b'a']).unwrap();
    assert_eq!(
        server::read_frame(&mut reader).unwrap(),
        (true, 1, b"a".to_vec())
    );
}
