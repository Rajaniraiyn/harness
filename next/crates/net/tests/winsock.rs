//! Windows loopback coverage through Client's Winsock selection.
#![cfg(all(windows, feature = "winsock"))]

#[expect(
    dead_code,
    reason = "the shared server exposes fixtures used by other test binaries"
)]
mod support;

use std::{
    future::poll_fn,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use futures_core::Stream;
use net::{Body, Bytes, Client, Config, Kind, Proxy, Request, Response, ws::Message};
use support::server;

const LIMIT: NonZeroUsize = NonZeroUsize::new(2 << 20).expect("nonzero limit");

fn client() -> Client {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    Client::new(config).expect("Winsock client")
}

async fn get(client: &Client, url: &str) -> Response {
    client
        .send(Request::get(url).expect("request"))
        .await
        .expect("response")
}

async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

#[test]
fn plain_http_reuses_an_idle_socket() {
    let origin = server::start();
    let path = "/small?tag=winsock_keepalive";
    testkit::block_on(async {
        let client = client();
        for _ in 0..2 {
            let response = get(&client, &origin.url(path)).await;
            assert_eq!(response.status.get(), 200);
            assert_eq!(
                response.body.collect(LIMIT).await.unwrap(),
                b"hello, world\n"[..]
            );
        }
    });
    let seen = origin.seen(path);
    assert_eq!(seen.len(), 2);
    assert_eq!((seen[0].method.as_str(), seen[0].body_len), ("GET", 0));
    let expected_host = origin.addr().to_string();
    assert_eq!(seen[0].header("host"), Some(expected_host.as_str()));
    assert_eq!(
        seen[0].conn, seen[1].conn,
        "the second request used the idle socket"
    );
}

/// A loopback origin that answers exactly once per complete request head (however the head is
/// split across reads) and counts the connections it accepted.
fn counting_origin() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let addr = listener.local_addr().expect("listener address");
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                let (mut pending, mut buf) = (Vec::new(), [0u8; 4096]);
                while let Ok(n @ 1..) = socket.read(&mut buf) {
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                        pending.drain(..end + 4);
                        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nhello, world\n";
                        if socket.write_all(reply).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    (addr, accepted)
}

#[test]
fn sequential_requests_share_one_connection() {
    let (addr, accepted) = counting_origin();
    testkit::block_on(async {
        let client = client();
        for _ in 0..20 {
            let response = get(&client, &format!("http://{addr}/")).await;
            assert_eq!(
                response.body.collect(LIMIT).await.unwrap(),
                b"hello, world\n"[..]
            );
        }
    });
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "one connection for 20 sequential GETs"
    );
}

#[test]
fn chunked_reads_resume_across_the_response_window() {
    testkit::block_on(async {
        let client = client();
        let url = server::start().alt_url("/bytes?n=1048576&chunked=1&tag=winsock_bytes");
        let data = get(&client, &url).await.body.collect(LIMIT).await.unwrap();
        assert_eq!(data.len(), 1 << 20);
        assert!(
            data.iter().copied().eq((0..251).cycle().take(1 << 20)),
            "every byte survived backpressure"
        );
    });
}

#[test]
fn streamed_chunked_upload_and_sse() {
    testkit::block_on(async {
        let client = client();
        let origin = server::start();
        let upload = [Bytes::from_static(b"one"), Bytes::from_static(b"two")].into_iter();
        let body = Body::from_stream(Items(upload), None);
        let request = Request::post(origin.url("/echo?tag=winsock_echo").as_str(), body).unwrap();
        let resp = client.send(request).await.unwrap();
        assert_eq!(resp.body.collect(LIMIT).await.unwrap(), b"onetwo"[..]);

        let mut events =
            net::sse::events(get(&client, &origin.url("/sse?n=3&size=0&tag=winsock_sse")).await)
                .unwrap();
        for n in 0..3 {
            let event = next(&mut events).await.unwrap().unwrap();
            assert_eq!(event.data.as_str().trim(), n.to_string());
        }
        assert!(next(&mut events).await.is_none(), "clean end-of-stream");
    });
}

#[test]
fn dropping_a_pending_response_closes_the_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let peer = scope.spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            read_head(&mut reader);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            let mut extra = String::new();
            assert_eq!(
                reader.read_line(&mut extra).unwrap(),
                0,
                "drop must close the socket"
            );
        });
        testkit::block_on(async {
            let response = get(&client(), &format!("http://{addr}/")).await;
            assert_eq!(response.status.get(), 200);
            drop(response);
        });
        peer.join().unwrap();
    });
}

#[test]
fn websocket_send_is_eager() {
    testkit::block_on(async {
        let req = Request::get(server::start().url("/ws?tag=winsock_ws").as_str()).unwrap();
        let mut ws = client().websocket(req).await.unwrap();
        let message = Message::Binary(Bytes::from_static(b"sent before polling"));
        drop(ws.send(message.clone()));
        assert_eq!(next(&mut ws).await.unwrap().unwrap(), message);
    });
}

#[test]
fn explicit_proxy_forwards_http_in_absolute_form() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap();
    thread::scope(|scope| {
        let peer = scope.spawn(move || {
            let (mut socket, _) = proxy.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_head(&mut BufReader::new(socket.try_clone().unwrap()));
            assert_eq!(request, "GET http://proxy-target.invalid/path?q=1 HTTP/1.1");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let mut config = Config::default();
        config.proxy = Proxy::Url(format!("http://{address}/").parse().unwrap());
        let client = Client::new(config).unwrap();
        testkit::block_on(async {
            let response = get(&client, "http://proxy-target.invalid/path?q=1").await;
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"ok"[..]);
        });
        peer.join().unwrap();
    });
}

fn read_head(reader: &mut impl BufRead) -> String {
    let mut request = String::new();
    reader.read_line(&mut request).expect("request line");
    loop {
        let mut header = String::new();
        let length = reader.read_line(&mut header).expect("header line");
        assert_ne!(length, 0, "EOF in request head");
        if header == "\r\n" {
            return request.trim_end().to_owned();
        }
    }
}

struct Items(std::array::IntoIter<Bytes, 2>);

impl Stream for Items {
    type Item = Result<Bytes, net::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.next().map(Ok))
    }
}

#[cfg(net_test_tls)]
#[test]
fn close_delimited_tls_checks_for_close_notify() {
    for announce in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                let mut tls = tls_peer(socket);
                read_head(&mut tls);
                tls.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello")
                    .unwrap();
                if announce {
                    tls.get_mut().conn.send_close_notify();
                }
                tls.get_mut().flush().unwrap();
            });
            testkit::block_on(async {
                let mut config = Config::default();
                config.proxy = Proxy::None;
                config.insecure_tls = true;
                let client = Client::new(config).unwrap();
                let mut body = get(&client, &format!("https://{addr}/")).await.body;
                assert_eq!(next(&mut body).await.unwrap().unwrap(), b"hello"[..]);
                if !announce {
                    assert_eq!(
                        next(&mut body).await.unwrap().unwrap_err().kind,
                        net::Kind::Protocol
                    );
                }
                assert!(next(&mut body).await.is_none(), "body ends once");
            });
            peer.join().unwrap();
        });
    }
}

#[cfg(net_test_tls)]
#[test]
fn explicit_proxy_establishes_a_connect_tunnel_before_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::scope(|scope| {
        let peer = scope.spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            assert_eq!(read_head(&mut reader), "CONNECT localhost:443 HTTP/1.1");
            socket
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .unwrap();
            let mut tls = tls_peer(socket);
            assert_eq!(read_head(&mut tls), "GET /through-tunnel HTTP/1.1");
            tls.get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
            tls.get_mut().flush().unwrap();
        });
        testkit::block_on(async {
            let mut config = Config::default();
            config.proxy = Proxy::Url(format!("http://{addr}/").parse().unwrap());
            config.insecure_tls = true;
            let client = Client::new(config).unwrap();
            let response = get(&client, "https://localhost/through-tunnel").await;
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"ok"[..]);
        });
        peer.join().unwrap();
    });
}

#[cfg(net_test_tls)]
fn tls_peer(
    socket: std::net::TcpStream,
) -> BufReader<rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>> {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("TLS peer setup");
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("TLS peer setup");
    let certificate =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("TLS peer setup");
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certificate.signing_key.serialize_der(),
    ));
    let mut config = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .expect("TLS peer setup")
    .with_no_client_auth()
    .with_single_cert(vec![certificate.cert.der().clone()], private)
    .expect("TLS peer setup");
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    BufReader::new(rustls::StreamOwned::new(
        rustls::ServerConnection::new(config.into()).expect("TLS peer setup"),
        socket,
    ))
}

#[test]
fn a_closed_keep_alive_does_not_lose_the_next_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (close, ready) = std::sync::mpsc::channel();
    let (closed, wait_for_close) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let peer = scope.spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            first
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            read_head(&mut BufReader::new(first.try_clone().unwrap()));
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none")
                .unwrap();
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(first);
            closed.send(()).unwrap();

            let (mut second, _) = listener.accept().unwrap();
            second
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let head = read_head(&mut BufReader::new(second.try_clone().unwrap()));
            assert_eq!(head, "GET /two HTTP/1.1");
            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\ntwo")
                .unwrap();
        });
        testkit::block_on(async {
            let client = client();
            let response = get(&client, &format!("http://{addr}/one")).await;
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"one"[..]);
            close.send(()).unwrap();
            wait_for_close.recv_timeout(Duration::from_secs(5)).unwrap();

            let response = get(&client, &format!("http://{addr}/two")).await;
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"two"[..]);
        });
        peer.join().unwrap();
    });
}

/// The head of a request and the `Content-Length` of its body.
fn read_request(reader: &mut impl BufRead) -> (String, usize) {
    let mut request = String::new();
    reader.read_line(&mut request).expect("request line");
    let mut length = 0;
    loop {
        let mut header = String::new();
        assert_ne!(
            reader.read_line(&mut header).expect("header"),
            0,
            "EOF in head"
        );
        if header == "\r\n" {
            return (request.trim_end().to_owned(), length);
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().expect("length");
        }
    }
}

struct Blocks(u32);

impl Stream for Blocks {
    type Item = Result<Bytes, net::Error>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready((self.0 > 0).then(|| {
            self.0 -= 1;
            Ok(Bytes::from(vec![7; 64 << 10]))
        }))
    }
}

/// A server that answers on the request head and then reads the body (full duplex): the upload
/// runs to its end, it is not abandoned when the head arrives.
#[test]
fn a_reply_on_the_request_head_does_not_end_the_upload() {
    const BLOCKS: u32 = 512;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let (_, length) = read_request(&mut reader);
        assert_eq!(length, BLOCKS as usize * (64 << 10));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
            .unwrap();
        // The head is out before one byte of the 32 MiB body is read.
        let mut left = length;
        let mut block = vec![0; 64 << 10];
        while left > 0 {
            let n = reader.read(&mut block[..left.min(64 << 10)]).unwrap();
            assert_ne!(n, 0, "the client stopped uploading with {left} bytes to go");
            left -= n;
        }
        socket.write_all(b"ok").unwrap();
    });
    testkit::block_on(async {
        let body = Body::from_stream(Blocks(BLOCKS), Some(u64::from(BLOCKS) * (64 << 10)));
        let request = Request::post(format!("http://{addr}/duplex").as_str(), body).unwrap();
        let response = client().send(request).await.unwrap();
        assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"ok"[..]);
    });
    peer.join().unwrap();
}

/// Bytes behind a complete body (a stray CRLF, a body on a 204) end the connection's reuse, not
/// the response, whatever shares a packet with the last byte.
#[test]
fn bytes_behind_a_complete_body_do_not_fail_the_response() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            read_request(&mut BufReader::new(socket.try_clone().unwrap()));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok\r\n")
                .unwrap();
        }
    });
    testkit::block_on(async {
        let client = client();
        for _ in 0..2 {
            let response = get(&client, &format!("http://{addr}/")).await;
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), b"ok"[..]);
        }
    });
    peer.join().unwrap();
}

/// A chunked body with no chunk and a `Content-Encoding` is an empty body, not a truncated one.
#[test]
fn an_empty_encoded_chunked_body_is_empty() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_request(&mut BufReader::new(socket.try_clone().unwrap()));
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\
                  Connection: close\r\n\r\n0\r\n\r\n",
            )
            .unwrap();
    });
    testkit::block_on(async {
        let response = get(&client(), &format!("http://{addr}/")).await;
        assert!(response.body.collect(LIMIT).await.unwrap().is_empty());
    });
    peer.join().unwrap();
}

/// A close frame the peer would reject is refused at the send, not framed and reported sent.
#[test]
fn an_invalid_close_is_refused_before_it_is_framed() {
    testkit::block_on(async {
        let close = |code: u16, reason: &str| {
            Message::Close(Some(net::ws::Close {
                code: std::num::NonZeroU16::new(code).unwrap(),
                reason: reason.to_owned().into(),
            }))
        };
        // The generic layer allows one close per socket, so each case has its own.
        let cases = [
            (close(1005, ""), false),
            (close(1006, ""), false),
            (close(1000, &"x".repeat(124)), false),
            (close(1000, &"x".repeat(123)), true),
        ];
        for (message, valid) in cases {
            let req = Request::get(server::start().url("/ws?tag=winsock_close").as_str()).unwrap();
            let mut ws = client().websocket(req).await.unwrap();
            let sent = ws.send(message).await;
            if valid {
                sent.unwrap();
            } else {
                assert_eq!(sent.unwrap_err().kind, Kind::Invalid);
            }
        }
    });
}

/// Dropping a WebSocket never un-sends: the message in flight and the close behind it reach
/// the peer whole.
#[test]
fn dropping_a_websocket_does_not_un_send() {
    const SIZE: usize = 8 << 20;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (go, wait) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (_stream, mut reader) = server::raw_ws_accept(&listener);
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        let (fin, op, payload) = server::read_frame(&mut reader).unwrap();
        assert_eq!(
            (fin, op, payload.len()),
            (true, 2, SIZE),
            "the message arrived whole"
        );
        let (_, op, payload) = server::read_frame(&mut reader).unwrap();
        assert_eq!(op, 8);
        assert_eq!(payload[..2], 1001u16.to_be_bytes());
    });
    testkit::block_on(async {
        let req = Request::get(format!("http://{addr}/").as_str()).unwrap();
        let mut ws = client().websocket(req).await.unwrap();
        drop(ws.send(Message::Binary(Bytes::from(vec![9; SIZE]))));
        drop(ws);
        go.send(()).unwrap();
    });
    peer.join().unwrap();
}

/// HTTP/2 over the loopback server's TLS origin (the TLS lane).
#[cfg(net_test_tls)]
mod h2 {
    use std::{future::Future, task::Poll};

    use net::Version;

    use super::*;

    fn tls_client() -> Client {
        let mut config = Config::default();
        config.proxy = Proxy::None;
        config.insecure_tls = true;
        Client::new(config).expect("Winsock client")
    }

    /// Polls every future until all are done, in order of their start.
    async fn join_all<T>(futures: Vec<Pin<Box<dyn Future<Output = T> + '_>>>) -> Vec<T> {
        let mut futures: Vec<_> = futures.into_iter().map(|f| (f, None)).collect();
        poll_fn(|cx| {
            let mut pending = false;
            for (future, done) in &mut futures {
                if done.is_none() {
                    match future.as_mut().poll(cx) {
                        Poll::Ready(value) => *done = Some(value),
                        Poll::Pending => pending = true,
                    }
                }
            }
            if pending {
                return Poll::Pending;
            }
            Poll::Ready(
                futures
                    .iter_mut()
                    .filter_map(|(_, done)| done.take())
                    .collect(),
            )
        })
        .await
    }

    #[test]
    fn requests_share_one_h2_connection() {
        let origin = server::start();
        let path = "/small?tag=winsock_h2_share";
        testkit::block_on(async {
            let client = tls_client();
            let url = origin.tls_url(path);
            let one = |client: &Client| {
                let client = client.clone();
                let url = url.clone();
                Box::pin(async move {
                    let response = get(&client, &url).await;
                    assert_eq!(response.version, Version::Http2);
                    response.body.collect(LIMIT).await.unwrap()
                }) as Pin<Box<dyn Future<Output = _>>>
            };
            // Cold: eight at once settle on one connection; then more reuse it.
            for body in join_all((0..8).map(|_| one(&client)).collect()).await {
                assert_eq!(body, b"hello, world\n"[..]);
            }
            one(&client).await;
        });
        let seen = origin.seen(path);
        assert_eq!(seen.len(), 9);
        assert!(
            seen.iter().all(|s| s.conn == seen[0].conn),
            "one connection for all of them: {seen:?}"
        );
    }

    #[test]
    fn large_bodies_flow_both_ways_under_flow_control() {
        testkit::block_on(async {
            let client = tls_client();
            let origin = server::start();
            let n = 4 << 20;
            let url = origin.tls_url(&format!("/bytes?n={n}&tag=winsock_h2_bytes"));
            let data = get(&client, &url)
                .await
                .body
                .collect(NonZeroUsize::new(n).unwrap())
                .await
                .unwrap();
            assert!(
                data.iter().copied().eq((0..251).cycle().take(n)),
                "every byte survived"
            );

            let blocks = vec![Bytes::from(vec![5; 64 << 10]); 16];
            let len = blocks.iter().map(Bytes::len).sum::<usize>() as u64;
            let body = Body::from_stream(Blocks2(blocks.into_iter()), Some(len));
            let request =
                Request::post(origin.tls_url("/echo?tag=winsock_h2_echo").as_str(), body).unwrap();
            let echoed = client
                .send(request)
                .await
                .unwrap()
                .body
                .collect(LIMIT)
                .await
                .unwrap();
            assert_eq!(echoed.len() as u64, len);
            assert!(echoed.iter().all(|&b| b == 5));
        });
    }

    struct Blocks2(std::vec::IntoIter<Bytes>);

    impl Stream for Blocks2 {
        type Item = Result<Bytes, net::Error>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.next().map(Ok))
        }
    }

    #[test]
    fn sse_and_dropped_responses_leave_the_connection_usable() {
        let origin = server::start();
        testkit::block_on(async {
            let client = tls_client();
            let mut events = net::sse::events(
                get(
                    &client,
                    &origin.tls_url("/sse?n=3&size=0&tag=winsock_h2_sse"),
                )
                .await,
            )
            .unwrap();
            for n in 0..3 {
                let event = next(&mut events).await.unwrap().unwrap();
                assert_eq!(event.data.as_str().trim(), n.to_string());
            }
            assert!(next(&mut events).await.is_none(), "clean end-of-stream");

            // A response dropped mid-body resets its stream only.
            let big = origin.tls_url("/bytes?n=8388608&tag=winsock_h2_drop");
            let mut body = get(&client, &big).await.body;
            assert!(next(&mut body).await.unwrap().is_ok());
            drop(body);
            let url = origin.tls_url("/small?tag=winsock_h2_after");
            let after = get(&client, &url).await;
            assert_eq!(after.version, Version::Http2);
            assert_eq!(
                after.body.collect(LIMIT).await.unwrap(),
                b"hello, world\n"[..]
            );
        });
        let conns: Vec<_> = [
            "/sse?n=3&size=0&tag=winsock_h2_sse",
            "/bytes?n=8388608&tag=winsock_h2_drop",
            "/small?tag=winsock_h2_after",
        ]
        .into_iter()
        .flat_map(|p| origin.seen(p))
        .map(|s| s.conn)
        .collect();
        assert!(conns.iter().all(|c| *c == conns[0]), "{conns:?}");
    }
}

// HTTP/3 discovers its UDP port on the TCP TLS origin before any application request uses it.
#[cfg(net_test_tls)]
#[path = "support/h3.rs"]
mod h3;

#[cfg(net_test_tls)]
fn h3_client() -> (Client, impl Fn(net::Url) -> net::BoxFuture<'static, ()>) {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    config.insecure_tls = true;
    net::h3_test_client(config).expect("HTTP/3 fixture client")
}

#[cfg(net_test_tls)]
async fn h3_gate(wait: impl Future<Output = ()>, message: &str) {
    use std::task::Poll;
    let mut wait = std::pin::pin!(wait);
    let mut deadline = std::pin::pin!(rt::sleep(Duration::from_secs(20)));
    let reached = poll_fn(|cx| {
        if wait.as_mut().poll(cx).is_ready() {
            Poll::Ready(true)
        } else if deadline.as_mut().poll(cx).is_ready() {
            Poll::Ready(false)
        } else {
            Poll::Pending
        }
    })
    .await;
    assert!(reached, "{message}");
}

#[cfg(net_test_tls)]
#[test]
fn h3_alt_svc_negotiates_and_transfers_in_both_directions() {
    let udp = h3::Origin::start();
    let origin = server::start();
    testkit::block_on(async {
        let (client, _) = h3_client();
        let advert = origin.tls_url(&format!("/small?h3_port={}", udp.port()));
        let first = get(&client, &advert).await;
        assert_eq!(first.version, net::Version::Http2);
        assert_eq!(
            first.body.collect(LIMIT).await.unwrap(),
            b"hello, world\n"[..]
        );

        let response = get(&client, &origin.tls_url("/bytes")).await;
        assert_eq!(
            response.version,
            net::Version::Http3,
            "the first request after Alt-Svc upgrades despite the pooled HTTP/2 connection"
        );
        let bytes = response.body.collect(LIMIT).await.unwrap();
        assert_eq!(bytes.len(), 1 << 20);
        assert!(bytes.iter().copied().eq((0..251).cycle().take(1 << 20)));

        let echo = origin.tls_url("/echo");
        for (n, expect_h3) in [(1 << 20, true), ((1 << 20) + 1, false)] {
            let upload = Bytes::from(vec![b'x'; n]);
            let request = Request::post(echo.as_str(), upload.clone()).unwrap();
            let response = client.send(request).await.unwrap();
            assert_eq!(response.version == net::Version::Http3, expect_h3);
            assert_eq!(response.body.collect(LIMIT).await.unwrap(), upload);
        }
        let clear = get(&client, &origin.tls_url("/clear-alt")).await;
        assert_eq!(clear.version, net::Version::Http3);
        assert_eq!(clear.body.collect(LIMIT).await.unwrap().len(), 1 << 20);
        let next = get(&client, &origin.tls_url("/small")).await;
        assert!(matches!(
            next.version,
            net::Version::Http1 | net::Version::Http2
        ));
    });
}

/// A UDP relay whose first flight is released by the test.
#[cfg(net_test_tls)]
struct SlowUdp {
    port: u16,
    gate: Option<tokio::sync::oneshot::Sender<()>>,
    probe: Option<tokio::sync::oneshot::Receiver<()>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

#[cfg(net_test_tls)]
#[derive(Clone, Copy)]
enum RelayGate {
    Start,
    RetransmittedInitial,
}

#[cfg(net_test_tls)]
impl SlowUdp {
    fn start(server: u16, pause_at: RelayGate) -> Self {
        use std::net::{Ipv4Addr, UdpSocket};

        let drop_initial = matches!(pause_at, RelayGate::RetransmittedInitial);
        let loopback = Ipv4Addr::LOCALHOST;
        let front = UdpSocket::bind((loopback, 0)).expect("relay front");
        let back = UdpSocket::bind((loopback, 0)).expect("relay back");
        back.connect((loopback, server)).expect("relay server");
        for socket in [&front, &back] {
            socket.set_nonblocking(true).expect("nonblocking");
        }
        let port = front.local_addr().expect("relay address").port();
        let (gate, mut released) = tokio::sync::oneshot::channel();
        let (seen, probe) = tokio::sync::oneshot::channel();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("UDP relay runtime")
                .block_on(async move {
                    let front = tokio::net::UdpSocket::from_std(front).expect("async front");
                    let back = tokio::net::UdpSocket::from_std(back).expect("async back");
                      if !drop_initial {
                          tokio::select! {
                              _ = &mut stopped => return,
                              _ = &mut released => {}
                          }
                    }
                      let mut seen = drop_initial.then_some(seen);
                      let mut initial: Option<(std::net::SocketAddr, Vec<u8>)> = None;
                    let mut outbound = [0u8; 2048];
                    let mut inbound = [0u8; 2048];
                    let mut client = None;
                    loop {
                        tokio::select! {
                            _ = &mut stopped => break,
                            result = front.recv_from(&mut outbound) => {
                                let (n, from) = result.expect("relay client datagram");
                                if let Some(observer) = seen.take() {
                                    assert!(
                                        n >= 1200 && outbound[0] & 0xf0 == 0xc0,
                                        "expected a padded QUIC v1 Initial"
                                    );
                                    let dcid = &outbound[6..6 + usize::from(outbound[5])];
                                    if let Some((first_peer, first_id)) = &initial {
                                        assert_eq!(
                                            (&from, dcid), (first_peer, first_id.as_slice()),
                                            "the same dial should probe after losing its Initial"
                                        );
                                        observer.send(()).expect("probe observer");
                                        tokio::select! {
                                            _ = &mut stopped => return,
                                            _ = &mut released => {}
                                        }
                                    } else {
                                        initial = Some((from, dcid.to_vec()));
                                        seen = Some(observer);
                                        continue; // Drop the first Initial.
                                    }
                                }
                                client = Some(from);
                                back.send(&outbound[..n]).await.expect("relay to server");
                            }
                            result = back.recv(&mut inbound), if client.is_some() => {
                                let n = result.expect("relay server datagram");
                                if let Some(to) = client {
                                    front.send_to(&inbound[..n], to).await.expect("relay to client");
                                }
                            }
                        }
                    }
                });
        });
        Self {
            port,
            gate: Some(gate),
            probe: drop_initial.then_some(probe),
            stop: Some(stop),
            worker: Some(worker),
        }
    }

    fn release(&mut self) {
        self.gate
            .take()
            .expect("released once")
            .send(())
            .expect("relay running");
    }
}

#[cfg(net_test_tls)]
impl Drop for SlowUdp {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            worker.join().expect("UDP relay stopped");
        }
    }
}

/// A QUIC handshake that the warm TCP connection outruns is no failure: it finishes on its own
/// completions and its session serves a later request, over HTTP/3.
#[cfg(net_test_tls)]
#[test]
fn h3_handshake_that_loses_to_a_warm_connection_serves_the_next_request() {
    let server = h3::Origin::start();
    let mut relay = SlowUdp::start(server.port(), RelayGate::Start);
    let origin = server::start();
    testkit::block_on(async {
        let (client, parked) = h3_client();
        let advert = origin.tls_url(&format!("/small?h3_port={}", relay.port));
        let seed = get(&client, &advert).await;
        assert!(matches!(
            seed.version,
            net::Version::Http1 | net::Version::Http2
        ));
        drop(seed.body.collect(LIMIT).await);
        let url = origin.tls_url("/small");
        let warm = get(&client, &url).await;
        assert!(matches!(
            warm.version,
            net::Version::Http1 | net::Version::Http2
        ));
        warm.body.collect(LIMIT).await.unwrap();
        relay.release();
        h3_gate(
            parked(net::Url::try_from(url.as_str()).unwrap()),
            "QUIC session was never parked",
        )
        .await;
        let response = get(&client, &url).await;
        assert_eq!(response.version, net::Version::Http3);
        response.body.collect(LIMIT).await.unwrap();
    });
}

#[cfg(net_test_tls)]
#[test]
fn h3_later_request_can_join_recovery_after_a_lost_initial() {
    use std::{future::Future, task::Poll};

    let server = h3::Origin::start();
    let mut relay = SlowUdp::start(server.port(), RelayGate::RetransmittedInitial);
    let origin = server::start();
    testkit::block_on(async {
        let (client, _) = h3_client();
        let advert = origin.tls_url(&format!("/small?h3_port={}", relay.port));
        let seed = get(&client, &advert).await;
        assert_eq!(seed.version, net::Version::Http2);
        seed.body.collect(LIMIT).await.unwrap();

        let url = origin.tls_url("/small");
        let fallback = get(&client, &url).await;
        assert_eq!(fallback.version, net::Version::Http2);
        fallback.body.collect(LIMIT).await.unwrap();
        h3_gate(
            async {
                relay.probe.take().unwrap().await.expect("Initial probe");
            },
            "QUIC never probed after the lost Initial",
        )
        .await;

        let mut request = std::pin::pin!(client.send(Request::get(url.as_str()).unwrap()));
        // Poll the route while the probe is still held, then let that same dial recover.
        assert!(
            poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        relay.release();
        let response = request.await.unwrap();
        assert_eq!(response.version, net::Version::Http3);
        assert_eq!(response.body.collect(LIMIT).await.unwrap().len(), 1 << 20);
    });
}

/// With nobody answering on UDP every request is served over TCP, and only one handshake is
/// ever started: while it is pending the later requests do not dial again.
#[cfg(net_test_tls)]
#[test]
fn h3_blackholed_udp_falls_back_with_one_handshake() {
    let udp = std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    udp.set_nonblocking(true).unwrap();
    let port = udp.local_addr().unwrap().port();
    let url = server::start().tls_url(&format!("/small?h3_port={port}"));
    testkit::block_on(async {
        let (client, _) = h3_client();
        let mut packet = [0u8; 1500];
        // The destination connection ids of the Initials that arrived: a retransmission
        // repeats its id, a second handshake has its own.
        let mut handshakes = std::collections::HashSet::new();
        for index in 0..6 {
            let response = get(&client, &url).await;
            assert!(matches!(
                response.version,
                net::Version::Http1 | net::Version::Http2
            ));
            drop(response.body.collect(LIMIT).await);
            if index == 1 && handshakes.is_empty() {
                udp.set_nonblocking(false).unwrap();
                udp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                let (n, _) = udp.recv_from(&mut packet).expect("first UDP Initial");
                assert!(n >= 1200 && packet[0] & 0x80 != 0);
                let id_len = usize::from(packet[5]);
                handshakes.insert(packet[6..6 + id_len].to_vec());
                udp.set_nonblocking(true).unwrap();
            }
            while let Ok((n, _)) = udp.recv_from(&mut packet) {
                assert!(n >= 1200 && packet[0] & 0x80 != 0, "an Initial");
                let id_len = usize::from(packet[5]);
                handshakes.insert(packet[6..6 + id_len].to_vec());
            }
            if index == 0 {
                assert!(
                    handshakes.is_empty(),
                    "the first request only learns the alternative"
                );
            }
        }
        assert_eq!(handshakes.len(), 1, "one handshake, however many requests");
    });
}

#[test]
#[ignore = "network: public HTTP/3 servers"]
fn h3_live_native_upload_interop() {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    config.redirects = 0;
    let deadlines = net::Timeouts {
        head: Duration::from_secs(20),
        idle: Some(Duration::from_secs(20)),
    };
    let client = Client::new(config).unwrap();
    let hosts = [
        "cloudflare-quic.com",
        "www.google.com",
        "www.facebook.com",
        "quic.nginx.org",
        "h2o.examp1e.net",
        "caddyserver.com",
        "www.litespeedtech.com",
    ];
    let failure = testkit::block_on(async {
        let mut failure = Vec::new();
        for host in hosts {
            let url = format!("https://{host}/");
            let seed = Request::get(url.as_str()).unwrap().timeouts(deadlines);
            let seed = client.send(seed).await;
            let pair = match seed {
                Ok(response) => {
                    eprintln!(
                        "{host} seed {} {}, alt-svc {:?}",
                        response.status,
                        response.version,
                        response.headers.get("alt-svc")
                    );
                    drop(response.body.collect(LIMIT).await);
                    let get = client
                        .send(Request::get(url.as_str()).unwrap().timeouts(deadlines))
                        .await;
                    let post = client
                        .send(
                            Request::post(url.as_str(), vec![b'x'; 1 << 20])
                                .unwrap()
                                .timeouts(deadlines),
                        )
                        .await;
                    (get, post)
                }
                Err(error) => (Err(error), Err(error)),
            };
            match pair {
                (Ok(get), Ok(post)) => {
                    eprintln!(
                        "{host} GET {} {}, POST {} {}",
                        get.status, get.version, post.status, post.version
                    );
                    if get.version != net::Version::Http3 || post.version != net::Version::Http3 {
                        failure.push(host);
                    }
                    drop(get.body.collect(LIMIT).await);
                    drop(post.body.collect(LIMIT).await);
                }
                (get, post) => {
                    eprintln!("{host} GET {:?}, POST {:?}", get.err(), post.err());
                    failure.push(host);
                }
            }
        }
        failure
    });
    assert!(
        failure.is_empty(),
        "HTTP/3 GET and POST did not negotiate on {failure:?}"
    );
}
