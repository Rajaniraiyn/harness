//! Windows-native coverage for the default WinHTTP transport.

#![cfg(all(windows, not(feature = "winsock")))]

#[expect(
    dead_code,
    reason = "the shared server exposes fixtures used by other test binaries"
)]
mod support;

use std::{
    collections::HashSet,
    future::{Future, poll_fn},
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, mpsc},
    task::{Context, Poll, Waker},
    thread,
    time::Duration,
};

use futures_core::Stream;
use net::{Body, Bytes, Client, Config, Kind, Method, Proxy, Request, Response, Text, ws::Message};
use support::server;

const WAIT: Duration = Duration::from_secs(5);

fn direct() -> Config {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    config
}

fn client() -> Client {
    Client::new(direct()).expect("WinHTTP client")
}

async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

async fn body(response: Response) -> Bytes {
    const LIMIT: NonZeroUsize = NonZeroUsize::new(8 << 20).expect("nonzero response limit");
    response.body.collect(LIMIT).await.expect("response body")
}

async fn get(client: &Client, url: &str) -> Response {
    client
        .send(Request::get(url).expect("loopback request"))
        .await
        .expect("response head")
}

#[test]
fn small_and_fixed_or_streamed_bytes() {
    let origin = server::start();
    rt::block_on(async {
        let client = client();
        assert_eq!(
            body(get(&client, &origin.url("/small")).await).await,
            "hello, world\n"
        );
        for chunked in [0, 1] {
            let response = get(
                &client,
                &origin.url(&format!("/bytes?n=70001&chunked={chunked}")),
            )
            .await;
            assert_eq!(response.body.len(), (chunked == 0).then_some(70_001));
            let data = body(response).await;
            assert_eq!(data.len(), 70_001);
            assert!(data.iter().copied().eq((0..251u8).cycle().take(data.len())));
        }
    });
}

#[derive(Default)]
struct PendingThenChunks(u8);

impl Stream for PendingThenChunks {
    type Item = Result<Bytes, net::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let state = self.0;
        self.0 += 1;
        match state {
            0 | 2 => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            1 => Poll::Ready(Some(Ok(Bytes::from_static(b"upload ")))),
            3 => Poll::Ready(Some(Ok(Bytes::from_static(b"stream")))),
            _ => Poll::Ready(None),
        }
    }
}

#[test]
fn full_known_and_chunked_uploads_reach_the_origin() {
    let origin = server::start();
    let url = origin.url("/echo?winhttp-upload");
    rt::block_on(async {
        let client = client();
        for payload in [
            Body::from("upload stream"),
            Body::from_stream(PendingThenChunks::default(), Some(13)),
            Body::from_stream(PendingThenChunks::default(), None),
        ] {
            let response = client
                .send(Request::post(url.as_str(), payload).unwrap())
                .await
                .unwrap();
            assert_eq!(body(response).await, "upload stream");
        }
    });
    let seen = origin.seen("/echo?winhttp-upload");
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].header("content-length"), Some("13"));
    assert_eq!(seen[1].header("content-length"), Some("13"));
    assert_eq!(seen[2].header("transfer-encoding"), Some("chunked"));
}

#[test]
fn sse_is_delivered_and_a_redirect_is_one_client_hop() {
    let origin = server::start();
    rt::block_on(async {
        let client = client();
        let response = get(&client, &origin.url("/sse?n=3")).await;
        let mut events = net::sse::Events::new(response.body);
        for item in ["0", "1", "2"] {
            assert_eq!(
                next(&mut events).await.unwrap().unwrap().data.as_str(),
                item
            );
        }
        assert!(next(&mut events).await.is_none());

        let redirect = origin.url("/redirect?to=%2Fredirect%3Fto%3D%252Fsmall");
        let mut config = direct();
        config.redirects = 0;
        let single_hop = Client::new(config).unwrap();
        assert_eq!(get(&single_hop, &redirect).await.status.get(), 302);
        let response = get(&client, &redirect).await;
        assert_eq!(response.url.as_ref(), origin.url("/small"));
        assert_eq!(body(response).await, "hello, world\n");
    });
}

#[test]
fn short_body_reports_protocol_once() {
    rt::block_on(async {
        let client = client();
        let mut body = get(&client, &server::start().url("/short")).await.body;
        loop {
            match next(&mut body).await {
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    assert_eq!(error.kind, Kind::Protocol);
                    break;
                }
                None => panic!("short response ended cleanly"),
            }
        }
        assert!(next(&mut body).await.is_none());
    });
}

fn read_request(socket: &mut BufReader<TcpStream>) -> String {
    let mut request = String::new();
    loop {
        let size = socket.read_line(&mut request).expect("request line");
        assert_ne!(size, 0, "peer closed before request");
        if request.ends_with("\r\n\r\n") {
            return request;
        }
    }
}

fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("loopback address")
    );
    (listener, url)
}

fn accept(listener: &TcpListener) -> BufReader<TcpStream> {
    let (socket, _) = listener.accept().expect("incoming connection");
    socket
        .set_read_timeout(Some(WAIT))
        .expect("fixture read timeout");
    BufReader::new(socket)
}

#[test]
fn dropping_a_pending_head_or_body_disconnects() {
    for send_head in [false, true] {
        let (listener, url) = listener();
        let (seen, request_seen) = mpsc::sync_channel(0);
        let (closed, peer_closed) = mpsc::sync_channel(0);
        let fixture = thread::spawn(move || {
            let mut socket = accept(&listener);
            assert!(read_request(&mut socket).starts_with("GET / HTTP/1.1\r\n"));
            if send_head {
                socket
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .unwrap();
            }
            seen.send(()).unwrap();
            let result = socket.read(&mut [0u8; 1]);
            closed.send(result).unwrap();
        });
        let client = client();
        if send_head {
            rt::block_on(async {
                let response = get(&client, &url).await;
                request_seen.recv_timeout(WAIT).unwrap();
                drop(response.body);
            });
        } else {
            let mut future = Box::pin(client.send(Request::get(url.as_str()).unwrap()));
            assert!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            request_seen.recv_timeout(WAIT).unwrap();
            drop(future);
        }
        let result = peer_closed.recv_timeout(WAIT).unwrap();
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset),
            "peer must see cancellation"
        );
        fixture.join().unwrap();
    }
}

#[test]
fn stale_reused_connection_can_be_resent_on_a_fresh_connection() {
    let (listener, url) = listener();
    let fixture = thread::spawn(move || {
        let mut first = accept(&listener);
        assert!(read_request(&mut first).starts_with("GET / HTTP/1.1"));
        first
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none")
            .unwrap();
        assert!(read_request(&mut first).starts_with("GET /again HTTP/1.1"));
        first.get_mut().shutdown(Shutdown::Both).unwrap();
        let mut second = accept(&listener);
        assert!(read_request(&mut second).starts_with("GET /again HTTP/1.1"));
        second
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\ntwo")
            .unwrap();
    });
    rt::block_on(async {
        let client = client();
        assert_eq!(body(get(&client, &url).await).await, "one");
        assert_eq!(
            body(get(&client, &format!("{url}again")).await).await,
            "two"
        );
    });
    fixture.join().unwrap();
}

#[test]
fn explicit_proxy_and_session_user_agent() {
    let (listener, proxy) = listener();
    let fixture = thread::spawn(move || {
        let mut socket = accept(&listener);
        let request = read_request(&mut socket);
        assert!(
            request.starts_with("GET http://example.invalid/proxied HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nuser-agent: winhttp-test\r\n")
        );
        socket
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });
    let mut config = direct();
    config.proxy = Proxy::Url(proxy.as_str().try_into().unwrap());
    config.user_agent = "winhttp-test".into();
    let client = Client::new(config).unwrap();
    rt::block_on(async {
        assert_eq!(
            body(get(&client, "http://example.invalid/proxied").await).await,
            "ok"
        );
    });
    fixture.join().unwrap();
}

#[test]
fn websocket_send_is_eager_and_receive_reassembles_messages() {
    let origin = server::start();
    rt::block_on(async {
        let client = client();
        let request = Request::get(origin.url("/ws").as_str()).unwrap();
        let mut socket = client.websocket(request).await.unwrap();
        let text = Message::Text(Text::from_static("eager"));
        drop(socket.send(text.clone()));
        assert_eq!(next(&mut socket).await.unwrap().unwrap(), text);
        let binary = Message::Binary(Bytes::from(vec![42; 70_000]));
        socket.send(binary.clone()).await.unwrap();
        assert_eq!(next(&mut socket).await.unwrap().unwrap(), binary);
        socket.send(Message::Close(None)).await.unwrap();
        assert_eq!(
            next(&mut socket).await.unwrap().unwrap(),
            Message::Close(None)
        );
        assert!(next(&mut socket).await.is_none());
    });
}

#[test]
fn draining_slowly_restarts_a_four_mebibyte_transfer() {
    rt::block_on(async {
        let client = client();
        let mut body = get(&client, &server::start().url("/bytes?n=4194304"))
            .await
            .body;
        let mut total = 0;
        while let Some(chunk) = next(&mut body).await {
            let chunk = chunk.unwrap();
            assert!(chunk.len() <= 256 << 10);
            assert!(
                chunk
                    .iter()
                    .copied()
                    .eq((0..251u8).cycle().skip(total % 251).take(chunk.len()))
            );
            total += chunk.len();
            // Yield once per chunk to let WinHTTP run ahead of the consumer.
            let mut yielded = false;
            poll_fn(|cx| {
                if std::mem::replace(&mut yielded, true) {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
        assert_eq!(total, 4 << 20);
    });
}

#[cfg(net_test_tls)]
#[test]
fn tls_validates_certificates_and_the_test_lane_can_trust_loopback() {
    let origin = server::start();
    let url = origin.tls_url("/small");
    rt::block_on(async {
        let client = client();
        let result = client.send(Request::get(url.as_str()).unwrap()).await;
        assert_eq!(result.unwrap_err().kind, Kind::Tls);
        let mut config = direct();
        config.insecure_tls = true;
        let client = Client::new(config).unwrap();
        assert_eq!(body(get(&client, &url).await).await, "hello, world\n");
        let echo = origin.tls_url("/echo");
        for len in [Some(13), None] {
            let upload = Body::from_stream(PendingThenChunks::default(), len);
            let request = Request::post(echo.as_str(), upload).unwrap();
            assert_eq!(
                body(client.send(request).await.unwrap()).await,
                "upload stream"
            );
        }
    });
}

#[cfg(net_test_tls)]
#[test]
fn multiplexed_streams_report_short_and_long_bodies() {
    let origin = server::start();
    rt::block_on(async {
        let mut config = direct();
        config.insecure_tls = true;
        let client = Client::new(config).unwrap();
        for path in ["/short", "/long"] {
            let url = origin.tls_url(path);
            let request = Request::get(url.as_str()).unwrap();
            let error = match client.send(request).await {
                Ok(response) => {
                    assert_eq!(response.version, net::Version::Http2);
                    response
                        .body
                        .collect(NonZeroUsize::new(1024).unwrap())
                        .await
                        .unwrap_err()
                }
                Err(error) => error,
            };
            assert_eq!(error.kind, Kind::Protocol, "{path}: {error}");
        }
    });
}

/// The server may have committed a request before it dropped the connection: a POST that met a
/// dead reused connection is an error, never a second send. A PUT is sent again.
#[test]
fn a_post_is_not_replayed_after_a_reused_connection_dies() {
    for (method, replayed) in [(Method::Post, false), (Method::Put, true)] {
        let (listener, url) = listener();
        let spare = listener.try_clone().unwrap();
        let fixture = thread::spawn(move || {
            let mut first = accept(&listener);
            assert!(read_request(&mut first).starts_with("GET / HTTP/1.1"));
            first
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none")
                .unwrap();
            let head = read_request(&mut first);
            assert!(head.starts_with(&format!("{} /again HTTP/1.1", method.as_str())));
            first.read_exact(&mut [0; 4]).unwrap();
            first.get_mut().shutdown(Shutdown::Both).unwrap();
            if replayed {
                let mut second = accept(&listener);
                assert!(read_request(&mut second).starts_with(&head[..head.find('\r').unwrap()]));
                second
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .unwrap();
            }
        });
        rt::block_on(async {
            let client = client();
            assert_eq!(body(get(&client, &url).await).await, "one");
            let mut request =
                Request::post(format!("{url}again").as_str(), Bytes::from_static(b"data")).unwrap();
            request.method = method;
            let result = client.send(request).await;
            if replayed {
                assert_eq!(body(result.expect("sent again")).await, "ok");
            } else {
                result.expect_err("committed once and not answered");
                spare.set_nonblocking(true).unwrap();
                assert_eq!(
                    spare.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock,
                    "no second connection carried it again"
                );
            }
        });
        fixture.join().unwrap();
    }
}

/// A streaming request body is polled by the caller's task, never from a WinHTTP callback
/// thread, also when it wakes itself instead of yielding.
#[test]
fn a_streaming_upload_is_polled_on_the_callers_thread_only() {
    struct Polled {
        sent: u8,
        pending: bool,
        threads: Arc<Mutex<HashSet<thread::ThreadId>>>,
    }
    impl Stream for Polled {
        type Item = Result<Bytes, net::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.threads.lock().unwrap().insert(thread::current().id());
            if self.sent == 8 {
                return Poll::Ready(None);
            }
            let wait = self.pending;
            self.pending = !wait;
            if wait {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.sent += 1;
            Poll::Ready(Some(Ok(Bytes::from_static(b"0123456789abcdef"))))
        }
    }
    let threads = Arc::default();
    let stream = Polled {
        sent: 0,
        pending: false,
        threads: Arc::clone(&threads),
    };
    let request = Request::post(
        server::start()
            .url("/echo?tag=winhttp_upload_thread")
            .as_str(),
        Body::from_stream(stream, None),
    )
    .unwrap();
    rt::block_on(async {
        let response = client().send(request).await.unwrap();
        assert_eq!(body(response).await.len(), 8 * 16);
    });
    assert_eq!(
        *threads.lock().unwrap(),
        HashSet::from([thread::current().id()])
    );
}

/// An IPv6 literal host reaches the connection call as an address.
#[test]
fn an_ipv6_literal_origin_is_reachable() {
    let Ok(listener) = TcpListener::bind("[::1]:0") else {
        return;
    };
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let fixture = thread::spawn(move || {
        let mut socket = accept(&listener);
        assert!(read_request(&mut socket).starts_with("GET / HTTP/1.1"));
        socket
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nv6")
            .unwrap();
    });
    rt::block_on(async { assert_eq!(body(get(&client(), &url).await).await, "v6") });
    fixture.join().unwrap();
}

/// Dropping a WebSocket never un-sends: the message in flight reaches the peer whole, and the
/// close queued behind it is not cut off by the drop.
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
        // WinHTTP closes the handle when the close frame is handed to the socket: the OS may
        // reset the connection before the peer reads it. When it arrives it is the 1001.
        if let Ok((_, op, payload)) = server::read_frame(&mut reader) {
            assert_eq!(op, 8);
            assert_eq!(payload[..2], 1001u16.to_be_bytes());
        }
    });
    rt::block_on(async {
        let req = Request::get(format!("http://{addr}/").as_str()).unwrap();
        let mut ws = client().websocket(req).await.unwrap();
        drop(ws.send(Message::Binary(Bytes::from(vec![9; SIZE]))));
        drop(ws);
        go.send(()).unwrap();
    });
    peer.join().unwrap();
}
