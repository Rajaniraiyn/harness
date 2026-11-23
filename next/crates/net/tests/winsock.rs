//! Windows loopback coverage through Client's Winsock selection.
#![cfg(all(windows, feature = "winsock"))]

mod support;

use std::{
    future::poll_fn,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    num::NonZeroUsize,
    pin::Pin,
    thread,
    time::Duration,
};

use futures_core::Stream;
use net::{Body, Bytes, Client, Config, Proxy, Request, Response, ws::Message};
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
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certificate.signing_key.serialize_der(),
    ));
    let mut config = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certificate.cert.der().clone()], private)
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    BufReader::new(rustls::StreamOwned::new(
        rustls::ServerConnection::new(config.into()).unwrap(),
        socket,
    ))
}

#[test]
fn constructing_the_client_starts_no_library_thread() {
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "isolated_constructor_census"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "constructor census failed: {}",
        String::from_utf8_lossy(&result.stdout)
    );
}

#[test]
#[ignore = "the parent test runs this alone in a separate process"]
fn isolated_constructor_census() {
    let before = testkit::threads().unwrap();
    let client = client();
    testkit::assert_no_new_threads(&before, "constructing Winsock client");
    drop(client);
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
