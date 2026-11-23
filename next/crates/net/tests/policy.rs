//! The client's policy core over a scripted transport: validation, head deadline, redirects,
//! credential stripping, and the body guard (declared length, size limit, idle limit).
//!
//! The cross-transport matrix over a real OS stack lives with the transports.

use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    num::NonZeroU64,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures_core::Stream;
use net::{
    Body, BoxFuture, Bytes, Client, Code, Config, Error, Kind, Method, Phase, Request, Response,
    Timeouts, Transport,
    testing::{MockTransport, Reply},
    ws,
};

const MS: Duration = Duration::from_millis(1);

fn config(edit: impl FnOnce(&mut Config)) -> Config {
    let mut config = Config::default();
    edit(&mut config);
    config
}

fn client(mock: &MockTransport) -> Client {
    Client::with_transport(Config::default(), mock.clone())
}

fn get(url: &str) -> Request {
    Request::get(url).expect("valid request")
}

fn fast(head: u64, idle: Option<u64>) -> Timeouts {
    Timeouts {
        head: Duration::from_millis(head),
        idle: idle.map(Duration::from_millis),
    }
}

fn err(kind: Kind, ctx: &'static str) -> Error {
    Error {
        kind,
        code: Code::None,
        ctx,
    }
}

fn redirect(status: u16, location: &str) -> Reply {
    Reply::new(status).header("location", location)
}

/// Every item of a body, up to and including its end.
async fn items(mut body: Body) -> Vec<Result<Bytes, Error>> {
    let mut out = Vec::new();
    while let Some(item) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        out.push(item);
    }
    out
}

async fn text(body: Body) -> String {
    let bytes = items(body)
        .await
        .into_iter()
        .flat_map(|item| item.expect("body"))
        .collect::<Vec<u8>>();
    String::from_utf8(bytes).expect("utf-8")
}

/// A streaming (not replayable) body.
fn stream(chunks: &[&'static str], len: Option<u64>) -> Body {
    struct Items(VecDeque<Result<Bytes, Error>>);

    impl Stream for Items {
        type Item = Result<Bytes, Error>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    let chunks = chunks.iter().map(|c| Ok(Bytes::from_static(c.as_bytes())));
    Body::from_stream(Items(chunks.collect()), len)
}

// ---- validation

#[test]
fn engine_owned_headers_are_invalid() {
    for name in ["host", "Content-Length", "transfer-encoding", "CONNECTION"] {
        let mock = MockTransport::new();
        mock.push(Reply::new(200));
        let request = get("http://a.test/").header(name, "x").expect("header");
        let error = rt::block_on(client(&mock).send(request)).expect_err(name);
        assert_eq!(error.kind, Kind::Invalid, "{name}");
        assert!(mock.requests().is_empty(), "{name}: nothing was sent");
    }
}

#[test]
fn a_streaming_body_is_checked_against_its_declared_length() {
    /// Reads the whole request body and answers with how that went.
    struct Reads;

    impl Transport for Reads {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            Box::pin(async move {
                let mut body = request.body;
                while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
                    chunk?;
                }
                Err(err(Kind::Io, "the body was fine"))
            })
        }
    }

    let client = Client::with_transport(Config::default(), Reads);
    let send = |body| {
        let mut request = get("http://a.test/");
        request.method = Method::Post;
        request.body = body;
        rt::block_on(client.send(request)).expect_err("always an error")
    };
    assert_eq!(send(stream(&["ab", "cd"], Some(4))).kind, Kind::Io);
    assert_eq!(send(stream(&["ab"], Some(4))).kind, Kind::Protocol, "short");
    assert_eq!(
        send(stream(&["abcd"], Some(2))).kind,
        Kind::Protocol,
        "long"
    );
    assert_eq!(
        send(stream(&["abcd"], None)).kind,
        Kind::Io,
        "unknown length"
    );
}

#[test]
fn websocket_wants_a_get() {
    let mock = MockTransport::new();
    let mut request = get("http://a.test/");
    request.method = Method::Post;
    let error = rt::block_on(client(&mock).websocket(request)).expect_err("post");
    assert_eq!(error.kind, Kind::Invalid);
    let request = get("http://a.test/").header("host", "x").expect("header");
    let error = rt::block_on(client(&mock).websocket(request)).expect_err("host");
    assert_eq!(error.kind, Kind::Invalid);
}

// ---- head deadline

#[test]
fn a_hung_head_times_out_and_cancels() {
    struct Hangs(Arc<AtomicBool>);

    struct Dropped(Arc<AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Transport for Hangs {
        fn send(&self, _: Request) -> BoxFuture<'static, Result<Response, Error>> {
            let guard = Dropped(Arc::clone(&self.0));
            Box::pin(async move {
                let _guard = guard;
                std::future::pending().await
            })
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let client = Client::with_transport(Config::default(), Hangs(Arc::clone(&dropped)));
    let started = Instant::now();
    let request = get("http://a.test/").timeouts(fast(50, None));
    let error = rt::block_on(client.send(request)).expect_err("timeout");
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
    assert!(started.elapsed() >= 50 * MS && started.elapsed() < Duration::from_secs(5));
    assert!(
        dropped.load(Ordering::SeqCst),
        "the transport future was dropped"
    );
}

#[test]
fn each_hop_has_its_own_head_deadline() {
    let mock = MockTransport::new();
    mock.push(redirect(302, "/next")).push(Reply::hang());
    let request = get("http://a.test/").timeouts(fast(50, None));
    let error = rt::block_on(client(&mock).send(request)).expect_err("timeout");
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
    assert_eq!(mock.requests().len(), 2);
}

#[test]
fn a_stalled_websocket_upgrade_times_out() {
    struct Stalls;

    impl Transport for Stalls {
        fn send(&self, _: Request) -> BoxFuture<'static, Result<Response, Error>> {
            Box::pin(std::future::pending())
        }

        fn websocket(&self, _: Request) -> BoxFuture<'static, Result<ws::WebSocket, Error>> {
            Box::pin(std::future::pending())
        }
    }

    let client = Client::with_transport(Config::default(), Stalls);
    let request = get("http://a.test/").timeouts(fast(50, None));
    let error = rt::block_on(client.websocket(request)).expect_err("timeout");
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
}

#[test]
fn a_head_at_or_after_the_deadline_loses() {
    // The head is ready on the very first poll, but only after the instant has passed.
    struct Late(MockTransport);

    impl Transport for Late {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            std::thread::sleep(20 * MS);
            self.0.send(request)
        }
    }

    let mock = MockTransport::new();
    mock.push(Reply::new(204)).push(Reply::new(204));
    let client = Client::with_transport(Config::default(), Late(mock));
    let request = get("http://a.test/").timeouts(fast(5, None));
    let error = rt::block_on(client.send(request)).expect_err("late");
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
    let request = get("http://a.test/").timeouts(fast(0, None));
    let error = rt::block_on(client.send(request)).expect_err("zero");
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
}

#[test]
fn a_pending_head_that_turns_ready_late_loses() {
    struct Gate(MockTransport, Arc<AtomicBool>);

    impl Transport for Gate {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            let open = Arc::clone(&self.1);
            let mut ready = self.0.send(request);
            Box::pin(poll_fn(move |cx| {
                if open.load(Ordering::SeqCst) {
                    ready.as_mut().poll(cx)
                } else {
                    Poll::Pending
                }
            }))
        }
    }

    let mock = MockTransport::new();
    mock.push(Reply::new(204));
    let open = Arc::new(AtomicBool::new(false));
    let client = Client::with_transport(Config::default(), Gate(mock, Arc::clone(&open)));
    let request = get("http://a.test/").timeouts(fast(10, None));
    let mut send = std::pin::pin!(client.send(request));
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(send.as_mut().poll(&mut cx).is_pending());
    // The head is ready, the deadline passed, and the executor polls only now.
    open.store(true, Ordering::SeqCst);
    std::thread::sleep(30 * MS);
    let Poll::Ready(Err(error)) = send.as_mut().poll(&mut cx) else {
        panic!("the late head loses");
    };
    assert_eq!(error.kind, Kind::Timeout(Phase::Head));
}

// ---- redirects

#[test]
fn a_chain_is_followed_to_the_final_response() {
    let mock = MockTransport::new();
    mock.push(redirect(301, "/b"))
        .push(redirect(302, "https://other.test/c?q=1"))
        .push(redirect(303, "d"))
        .push(Reply::new(200).chunk("done"));
    let response = rt::block_on(client(&mock).send(get("http://a.test/a"))).expect("send");
    assert_eq!(response.status.get(), 200);
    assert_eq!(response.url.to_string(), "https://other.test/d");
    let urls: Vec<_> = mock.requests().iter().map(|s| s.url.to_string()).collect();
    assert_eq!(
        urls,
        [
            "http://a.test/a",
            "http://a.test/b",
            "https://other.test/c?q=1",
            "https://other.test/d"
        ]
    );
    assert_eq!(rt::block_on(text(response.body)), "done");
}

#[test]
fn the_hop_limit_is_enforced() {
    let mock = MockTransport::new();
    for _ in 0..4 {
        mock.push(redirect(302, "/again"));
    }
    let client = Client::with_transport(config(|c| c.redirects = 2), mock.clone());
    let error = rt::block_on(client.send(get("http://a.test/"))).expect_err("loop");
    assert_eq!(error.kind, Kind::TooManyRedirects);
    assert_eq!(mock.requests().len(), 3, "the request and two hops");
}

#[test]
fn zero_redirects_returns_the_3xx() {
    let mock = MockTransport::new();
    mock.push(redirect(302, "/next").chunk("moved"));
    let client = Client::with_transport(config(|c| c.redirects = 0), mock.clone());
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    assert_eq!(response.status.get(), 302);
    assert_eq!(response.headers.get("location"), Some("/next"));
    assert_eq!(rt::block_on(text(response.body)), "moved");
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn what_is_not_followable_is_returned() {
    for reply in [
        Reply::new(302),
        redirect(302, "ftp://a.test/"),
        redirect(302, "http://[bad"),
        redirect(300, "/x"),
        redirect(304, "/x"),
        redirect(305, "/x"),
    ] {
        let mock = MockTransport::new();
        mock.push(reply);
        let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
        assert!(response.status.is_redirect());
        assert_eq!(mock.requests().len(), 1);
    }
}

#[test]
fn methods_and_bodies_follow_rfc_9110() {
    // (status, method, followed method, whether the body goes along)
    let cases = [
        (301, Method::Post, Method::Get, false),
        (302, Method::Post, Method::Get, false),
        (303, Method::Put, Method::Get, false),
        (303, Method::Head, Method::Head, true),
        (301, Method::Put, Method::Put, true),
        (307, Method::Post, Method::Post, true),
        (308, Method::Patch, Method::Patch, true),
        (302, Method::Delete, Method::Delete, true),
    ];
    for (status, method, followed, keeps_body) in cases {
        let mock = MockTransport::new();
        mock.push(redirect(status, "/next")).push(Reply::new(200));
        let mut request = get("http://a.test/");
        request.method = method;
        request.body = Body::from("payload");
        request
            .headers
            .append("content-type", "text/plain")
            .expect("header");
        request.headers.append("x-keep", "1").expect("header");
        rt::block_on(client(&mock).send(request)).expect("send");
        let seen = mock.requests();
        assert_eq!(seen[0].body.as_deref(), Some(&b"payload"[..]));
        assert_eq!(seen[1].method, followed, "{status} {method:?}");
        let want = keeps_body.then_some(&b"payload"[..]);
        let body = seen[1].body.as_deref().filter(|b| !b.is_empty());
        assert_eq!(body, want, "{status} {method:?}");
        assert_eq!(seen[1].headers.get("content-type").is_some(), keeps_body);
        assert_eq!(seen[1].headers.get("x-keep"), Some("1"));
    }
}

#[test]
fn a_streaming_body_cannot_follow_a_307() {
    let mock = MockTransport::new();
    mock.push(redirect(307, "/next")).push(Reply::new(200));
    let mut request = get("http://a.test/");
    request.method = Method::Post;
    request.body = stream(&["ab", "cd"], Some(4));
    let response = rt::block_on(client(&mock).send(request)).expect("send");
    assert_eq!(response.status.get(), 307);
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn a_streaming_body_is_dropped_by_a_302() {
    let mock = MockTransport::new();
    mock.push(redirect(302, "/next")).push(Reply::new(200));
    let mut request = get("http://a.test/");
    request.method = Method::Post;
    request.body = stream(&["ab"], None);
    let response = rt::block_on(client(&mock).send(request)).expect("send");
    assert_eq!(response.status.get(), 200);
    let seen = mock.requests();
    assert_eq!(seen[1].method, Method::Get);
    assert_eq!(seen[1].body.as_deref(), Some(&b""[..]));
}

// ---- credentials

fn with_credentials(url: &str) -> Request {
    let mut request = get(url);
    for (name, value) in [
        ("authorization", "Bearer s3cret"),
        ("cookie", "session=s3cret"),
        ("proxy-authorization", "Basic s3cret"),
        ("x-api-key", "s3cret"),
        ("x-vendor", "s3cret"),
    ] {
        request
            .headers
            .insert_sensitive(name, value)
            .expect("header");
    }
    request.headers.append("x-keep", "visible").expect("header");
    request
}

#[test]
fn credentials_do_not_cross_origins() {
    for target in [
        "https://a.test/landed",
        "http://a.test:8080/landed",
        "http://b.test/landed",
    ] {
        let mock = MockTransport::new();
        mock.push(redirect(307, target)).push(Reply::new(200));
        rt::block_on(client(&mock).send(with_credentials("http://a.test/start"))).expect("send");
        let seen = mock.requests();
        assert_eq!(
            seen[0].headers.iter().len(),
            6,
            "the first hop carries everything"
        );
        let names: Vec<_> = seen[1].headers.iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["x-keep"], "{target}");
    }
}

#[test]
fn credentials_stay_on_the_same_origin_and_stay_sensitive() {
    let mock = MockTransport::new();
    mock.push(redirect(307, "http://A.test:80/landed"))
        .push(Reply::new(200));
    rt::block_on(client(&mock).send(with_credentials("http://a.test/start"))).expect("send");
    let second = &mock.requests()[1];
    assert_eq!(second.headers.get("authorization"), Some("Bearer s3cret"));
    assert_eq!(second.headers.iter().len(), 6);
    let shown = format!("{:?}", second.headers);
    assert!(
        !shown.contains("s3cret") && shown.contains("<redacted>"),
        "{shown}"
    );
}

// ---- the body guard

#[test]
fn a_short_body_is_one_protocol_error() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("abcd").declared(10));
    let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
    assert_eq!(response.body.len(), Some(10));
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].as_ref().expect("chunk"), "abcd");
    assert_eq!(got[1].as_ref().expect_err("short").kind, Kind::Protocol);
}

#[test]
fn a_long_body_is_one_protocol_error() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").chunk("cdef").declared(4));
    let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].as_ref().expect("chunk"), "ab");
    assert_eq!(got[1].as_ref().expect_err("long").kind, Kind::Protocol);
}

#[test]
fn a_body_of_the_declared_length_ends_cleanly() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").chunk("cd"));
    let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
    assert_eq!(response.body.len(), Some(4));
    assert_eq!(rt::block_on(text(response.body)), "abcd");
}

#[test]
fn max_body_cuts_the_stream() {
    let mock = MockTransport::new();
    mock.push(
        Reply::new(200)
            .chunk("abc")
            .chunk("def")
            .fail(err(Kind::Io, "late")),
    );
    let limit = NonZeroU64::new(4);
    let client = Client::with_transport(config(|c| c.max_body = limit), mock);
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].as_ref().expect("chunk"), "abc");
    assert_eq!(got[1].as_ref().expect_err("limit").kind, Kind::BodyLimit);
}

#[test]
fn a_declared_length_over_max_body_fails_before_any_byte() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").declared(100));
    let client = Client::with_transport(config(|c| c.max_body = NonZeroU64::new(10)), mock);
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].as_ref().expect_err("limit").kind, Kind::BodyLimit);
}

#[test]
fn a_body_error_passes_through_once_then_the_stream_is_fused() {
    let error = err(Kind::Io, "reset");
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").fail(error));
    let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
    let mut body = response.body;
    let mut next = || rt::block_on(poll_fn(|cx| Pin::new(&mut body).poll_next(cx)));
    assert_eq!(next().expect("chunk").expect("ok"), "ab");
    assert_eq!(next().expect("error").expect_err("io"), error);
    assert!(next().is_none() && next().is_none());
}

#[test]
fn the_transports_error_is_the_sends_error() {
    let error = err(Kind::Dns, "no such host");
    let mock = MockTransport::new();
    mock.push(Reply::err(error));
    assert_eq!(
        rt::block_on(client(&mock).send(get("http://a.test/"))).expect_err("dns"),
        error
    );
}

#[test]
fn an_idle_body_times_out_once_while_the_consumer_waits() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").pending());
    let request = get("http://a.test/").timeouts(fast(1000, Some(60)));
    let response = rt::block_on(client(&mock).send(request)).expect("send");
    let started = Instant::now();
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].as_ref().expect("chunk"), "ab");
    assert_eq!(
        got[1].as_ref().expect_err("idle").kind,
        Kind::Timeout(Phase::Idle)
    );
    assert!(started.elapsed() >= 60 * MS && started.elapsed() < Duration::from_secs(5));
}

#[test]
fn no_idle_limit_never_times_out() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("ab").pending());
    let request = get("http://a.test/").timeouts(fast(1000, None));
    let mut body = rt::block_on(client(&mock).send(request))
        .expect("send")
        .body;
    let outcome = rt::block_on(async {
        let first = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await;
        assert!(first.is_some());
        let mut next = std::pin::pin!(poll_fn(|cx| Pin::new(&mut body).poll_next(cx)));
        let mut nap = std::pin::pin!(rt::sleep(120 * MS));
        poll_fn(|cx| {
            if let Poll::Ready(item) = next.as_mut().poll(cx) {
                return Poll::Ready(Some(item));
            }
            nap.as_mut().poll(cx).map(|()| None)
        })
        .await
    });
    assert!(outcome.is_none(), "{outcome:?}");
}

// ---- cancellation

#[test]
fn dropping_the_body_drops_the_transfer() {
    struct Watched(Arc<AtomicBool>);

    impl Drop for Watched {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl Stream for Watched {
        type Item = Result<Bytes, Error>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    struct Streams(Arc<AtomicBool>);

    impl Transport for Streams {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            let body = Body::from_stream(Watched(Arc::clone(&self.0)), None);
            Box::pin(std::future::ready(Ok(Response {
                status: net::Status::try_from(200).expect("status"),
                version: net::Version::Http1,
                url: request.url,
                headers: net::Headers::new(),
                body,
            })))
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let client = Client::with_transport(Config::default(), Streams(Arc::clone(&dropped)));
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    assert!(!dropped.load(Ordering::SeqCst));
    drop(response);
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn a_long_chunk_fails_without_waiting_for_the_end() {
    let mock = MockTransport::new();
    mock.push(Reply::new(200).chunk("abcdef").declared(2).pending());
    let response = rt::block_on(client(&mock).send(get("http://a.test/"))).expect("send");
    let mut body = response.body;
    let first = rt::block_on(poll_fn(|cx| Pin::new(&mut body).poll_next(cx)));
    assert_eq!(first.expect("item").expect_err("long").kind, Kind::Protocol);
    assert!(rt::block_on(poll_fn(|cx| Pin::new(&mut body).poll_next(cx))).is_none());
}

#[test]
fn futures_are_send_and_static() {
    fn check<T: Send + 'static>(_: &T) {}
    let client = Client::with_transport(Config::default(), MockTransport::new());
    check(&client.send(get("http://a.test/")));
    check(&client.websocket(get("http://a.test/")));
}

#[test]
fn max_body_also_refuses_an_in_memory_body() {
    struct Full;

    impl Transport for Full {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            Box::pin(std::future::ready(Ok(Response {
                status: net::Status::try_from(200).expect("status"),
                version: net::Version::Http1,
                url: request.url,
                headers: net::Headers::new(),
                body: Body::from("abcdef"),
            })))
        }
    }

    let limit = NonZeroU64::new(3);
    let client = Client::with_transport(config(|c| c.max_body = limit), Full);
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    let got = rt::block_on(items(response.body));
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].as_ref().expect_err("limit").kind, Kind::BodyLimit);

    let limit = NonZeroU64::new(6);
    let client = Client::with_transport(config(|c| c.max_body = limit), Full);
    let response = rt::block_on(client.send(get("http://a.test/"))).expect("send");
    assert!(response.body.is_replayable(), "within the limit: untouched");
}
