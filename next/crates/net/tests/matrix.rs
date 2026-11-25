//! The cross-transport matrix: the cases every OS stack must pass, over
//! `Client::new(Config::default())` (the stack of the target this is built for: libcurl on
//! Linux, WinHTTP on Windows, `--features winsock` for the Winsock stack) against the one
//! loopback server of `support::server`. Nothing here names a stack.
//!
//! Every test drives `rt::block_on`. The server isolates tests from each other with a
//! `tag=<test name>` query parameter on each route.
//!
//! The process-wide checks (thread census, bounded memory) live in `matrix_process.rs`: they
//! need a process no other test shares.

#![cfg(any(windows, target_os = "linux"))]

#[expect(
    dead_code,
    reason = "the one loopback server serves more tests than this file runs"
)]
mod support;

use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    num::{NonZeroU16, NonZeroU64},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_core::Stream;
use net::{
    Body, Bytes, Client, Code, Config, Error, Kind, Method, Phase, Proxy, Request, Timeouts, sse,
    ws::{Close, Message, WebSocket},
};
use support::server::{self, Server};

const MS: Duration = Duration::from_millis(1);

fn server() -> &'static Server {
    server::start()
}

/// Drives `future` on `rt::block_on`; a wedged one fails the test after a minute instead of
/// hanging it.
fn run<F: Future>(future: F) -> F::Output {
    rt::block_on(async {
        let mut future = std::pin::pin!(future);
        let mut deadline = std::pin::pin!(rt::sleep(Duration::from_secs(60)));
        poll_fn(|cx| {
            if let Poll::Ready(output) = future.as_mut().poll(cx) {
                return Poll::Ready(output);
            }
            assert!(
                deadline.as_mut().poll(cx).is_pending(),
                "the test is wedged"
            );
            Poll::Pending
        })
        .await
    })
}

/// A client over the OS stack, direct (no environment proxy), with `edit` applied.
fn client_with(edit: impl FnOnce(&mut Config)) -> Client {
    let mut config = Config::default();
    config.proxy = Proxy::None;
    edit(&mut config);
    Client::new(config).expect("the OS stack is available")
}

fn client() -> Client {
    client_with(|_| {})
}

/// A WebSocket to `path` on the loopback server, or `None` where this stack has none: libcurl
/// can be built without WebSocket support, and `Unsupported` is then its complete, distinct
/// answer (any other failure is a test failure). The positive wire cases run wherever the
/// stack upgrades, which is every lane that supplies a WebSocket-capable libcurl.
async fn upgrade(client: &Client, path: &str) -> Option<WebSocket> {
    match client.websocket(get(&server().url(path))).await {
        Ok(socket) => Some(socket),
        Err(error) if error.kind == Kind::Unsupported => None,
        Err(error) => panic!("an upgrade: {error}"),
    }
}

fn post(url: &str, body: impl Into<Body>) -> Request {
    Request::post(url, body).expect("a valid request")
}

fn get(url: &str) -> Request {
    Request::get(url).expect("a valid request")
}

/// The next item of any stream.
async fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}

/// Every item of a body, errors included.
async fn items(mut body: Body) -> Vec<Result<Bytes, Error>> {
    let mut all = Vec::new();
    while let Some(item) = next(&mut body).await {
        all.push(item);
    }
    all
}

/// The bytes of a body, or its first error.
async fn bytes(body: Body) -> Result<Vec<u8>, Error> {
    let mut all = Vec::new();
    for chunk in items(body).await {
        all.extend_from_slice(&chunk?);
    }
    Ok(all)
}

/// The bytes and the errors of a body.
async fn drain(body: Body) -> (Vec<u8>, Vec<Error>) {
    let (mut all, mut errors) = (Vec::new(), Vec::new());
    for item in items(body).await {
        match item {
            Ok(chunk) => all.extend_from_slice(&chunk),
            Err(error) => errors.push(error),
        }
    }
    (all, errors)
}

/// The server's `/bytes` pattern: byte `i` is `i % 251`.
fn is_pattern(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .all(|(i, &b)| usize::from(b) == i % 251)
}

/// Percent-encodes everything but ASCII letters and digits, for a query value.
fn pct(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("UTF-8 body")
}

type Task<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Runs the futures to completion together; their outputs in order.
async fn join_all<'a, T>(futures: Vec<Task<'a, T>>) -> Vec<T> {
    let mut slots: Vec<Result<T, Task<'a, T>>> = futures.into_iter().map(Err).collect();
    poll_fn(|cx: &mut Context<'_>| {
        let mut pending = false;
        for slot in &mut slots {
            if let Err(future) = slot {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *slot = Ok(value),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    slots
        .into_iter()
        .map(|slot| match slot {
            Ok(value) => value,
            Err(_) => unreachable!("every future finished"),
        })
        .collect()
}

/// A stream of ready items.
struct Items(VecDeque<Result<Bytes, Error>>);

impl Stream for Items {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front())
    }
}

/// A request body of `chunks` that is pending (and wakes itself) before every chunk.
struct Yielding {
    chunks: VecDeque<Bytes>,
    ready: bool,
}

impl Yielding {
    fn body(chunks: &[&'static str], len: Option<u64>) -> Body {
        Body::from_stream(
            Self {
                chunks: chunks
                    .iter()
                    .map(|c| Bytes::from_static(c.as_bytes()))
                    .collect(),
                ready: false,
            },
            len,
        )
    }
}

impl Stream for Yielding {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.chunks.is_empty() {
            return Poll::Ready(None);
        }
        self.ready = !self.ready;
        if self.ready {
            Poll::Ready(self.chunks.pop_front().map(Ok))
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

// ---- Responses ----------------------------------------------------------------------------

#[test]
fn get_small() {
    run(async {
        let url = server().url("/small?tag=get_small");
        let res = client().send(get(&url)).await.expect("a response");
        assert_eq!(res.status.get(), 200);
        assert_eq!(res.headers.get("content-type"), Some("text/plain"));
        assert_eq!(
            res.url.to_string(),
            url,
            "the URL that produced the response"
        );
        assert_eq!(
            text(bytes(res.body).await.expect("a body")),
            "hello, world\n"
        );
        let seen = server().seen("/small?tag=get_small");
        let agent = seen[0].header("user-agent").expect("a user agent");
        assert!(agent.starts_with("libharness/"), "{agent}");
    });
}

#[test]
fn request_headers_reach_the_server() {
    run(async {
        let req = get(&server().url("/small?tag=headers"))
            .header("x-custom", "one")
            .and_then(|r| r.header("x-custom", "two"))
            .and_then(|r| r.header("user-agent", "matrix/1"))
            .expect("headers");
        client().send(req).await.expect("a response");
        let seen = &server().seen("/small?tag=headers")[0];
        let custom: Vec<_> = (seen.headers.iter())
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-custom"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(custom, ["one", "two"], "repeated fields are kept in order");
        assert_eq!(
            seen.header("user-agent"),
            Some("matrix/1"),
            "the request's own wins"
        );
    });
}

#[test]
fn a_request_carries_only_the_headers_it_was_given() {
    run(async {
        let c = client();
        c.send(get(&server().url("/small?tag=bare_get")))
            .await
            .expect("a response");
        let seen = &server().seen("/small?tag=bare_get")[0];
        assert_eq!(seen.header("accept"), None, "no default `Accept`");
        let bare = post(&server().url("/echo?tag=bare_post"), "{}");
        c.send(bare).await.expect("a response");
        let seen = &server().seen("/echo?tag=bare_post")[0];
        assert_eq!(seen.header("content-type"), None, "a body is no form");
        let typed = post(&server().url("/echo?tag=typed_post"), "{}")
            .header("content-type", "application/json")
            .expect("a header");
        c.send(typed).await.expect("a response");
        let seen = &server().seen("/echo?tag=typed_post")[0];
        assert_eq!(seen.header("content-type"), Some("application/json"));
    });
}

#[test]
fn head_has_a_length_and_no_body() {
    run(async {
        let mut req = get(&server().url("/small?tag=head"));
        req.method = Method::Head;
        let res = client().send(req).await.expect("a response");
        assert_eq!(res.status.get(), 200);
        assert_eq!(res.headers.get("content-length"), Some("13"));
        assert!(
            items(res.body).await.is_empty(),
            "a HEAD response has no body"
        );
    });
}

#[test]
fn an_error_status_is_a_response() {
    run(async {
        let res = client()
            .send(get(&server().url("/nowhere?tag=404")))
            .await
            .expect("a response");
        assert_eq!(res.status.get(), 404);
        assert_eq!(bytes(res.body).await.expect("a body"), b"");
    });
}

#[test]
fn bodies_declared_and_chunked() {
    run(async {
        let c = client();
        for (chunked, tag) in [(0, "declared"), (1, "chunked")] {
            let url = server().url(&format!(
                "/bytes?tag=bytes_{tag}&n=100000&chunked={chunked}"
            ));
            let res = c.send(get(&url)).await.expect("a response");
            let declared = res.headers.get("content-length").is_some();
            assert_eq!(
                declared,
                chunked == 0,
                "{tag}: Content-Length only when declared"
            );
            let body = bytes(res.body).await.expect("a body");
            assert!(
                body.len() == 100_000 && is_pattern(&body),
                "{tag}: the whole pattern"
            );
        }
        let url = server().url("/bytes?tag=bytes_empty&n=0");
        let res = c.send(get(&url)).await.expect("a response");
        assert!(
            items(res.body).await.is_empty(),
            "an empty body ends at once"
        );
    });
}

#[test]
fn server_sent_events() {
    run(async {
        let c = client();
        let res = c
            .send(get(&server().url("/sse?tag=sse&n=5&gap_ms=2")))
            .await
            .expect("a response");
        let mut events = sse::events(res).expect("an event stream");
        let mut data = Vec::new();
        while let Some(event) = next(&mut events).await {
            data.push(event.expect("an event").data.to_string());
        }
        assert_eq!(data, ["0", "1", "2", "3", "4"]);

        // Events bigger than any transport buffer.
        let res = c
            .send(get(&server().url("/sse?tag=sse_big&n=3&size=100000")))
            .await
            .expect("a response");
        let mut events = sse::events(res).expect("an event stream");
        for i in 0..3 {
            let event = next(&mut events)
                .await
                .expect("an event")
                .expect("a valid event");
            assert_eq!(
                event.data.len(),
                i.to_string().len() + 1 + 100_000,
                "event {i}"
            );
        }
        assert!(next(&mut events).await.is_none(), "the stream ends");
    });
}

// ---- Requests -----------------------------------------------------------------------------

#[test]
fn post_echoes_a_full_body() {
    run(async {
        let req = post(&server().url("/echo?tag=post_full"), "payload")
            .header("content-type", "text/x-matrix")
            .expect("a request");
        let res = client().send(req).await.expect("a response");
        assert_eq!(res.headers.get("content-type"), Some("text/x-matrix"));
        assert_eq!(text(bytes(res.body).await.expect("a body")), "payload");
        let seen = &server().seen("/echo?tag=post_full")[0];
        assert_eq!((seen.method.as_str(), seen.body_len), ("POST", 7));
    });
}

#[test]
fn post_echoes_a_streamed_body() {
    run(async {
        let c = client();
        // A known length: sent as such.
        let body = Yielding::body(&["ab", "cd", "ef"], Some(6));
        let req = post(&server().url("/echo?tag=post_known"), body);
        let res = c.send(req).await.expect("a response");
        assert_eq!(text(bytes(res.body).await.expect("a body")), "abcdef");
        let seen = &server().seen("/echo?tag=post_known")[0];
        assert_eq!(seen.body_len, 6);
        assert_eq!(seen.header("content-length"), Some("6"));

        // An unknown length: chunked.
        let body = Yielding::body(&["one,", "two,", "three"], None);
        let req = post(&server().url("/echo?tag=post_unknown"), body);
        let res = c.send(req).await.expect("a response");
        assert_eq!(
            text(bytes(res.body).await.expect("a body")),
            "one,two,three"
        );
        let seen = &server().seen("/echo?tag=post_unknown")[0];
        assert_eq!(seen.header("transfer-encoding"), Some("chunked"));

        // Bigger than any transport buffer, in memory.
        let big = vec![7u8; 3 << 20];
        let req = post(&server().url("/echo?tag=post_big"), big.clone());
        let res = c.send(req).await.expect("a response");
        assert!(
            bytes(res.body).await.expect("a body") == big,
            "3 MiB come back intact"
        );
    });
}

#[test]
fn a_failing_request_body_fails_the_request() {
    run(async {
        let failure = Error {
            kind: Kind::Io,
            code: Code::None,
            ctx: "test body",
        };
        let items = vec![Ok(Bytes::from_static(b"start")), Err(failure)];
        let body = Body::from_stream(Items(items.into()), None);
        let req = post(&server().url("/echo?tag=post_fails"), body);
        let result = client().send(req).await;
        assert!(result.is_err(), "the body's error ends the request");
    });
}

// ---- Deadlines and cancellation ------------------------------------------------------------

#[test]
fn a_silent_server_times_out_at_the_head_and_the_transfer_ends() {
    run(async {
        let timeouts = Timeouts {
            head: 200 * MS,
            idle: None,
        };
        let silent = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/stall", silent.local_addr().expect("address"));
        let error = client()
            .send(get(&url).timeouts(timeouts))
            .await
            .expect_err("no head");
        assert_eq!(error.kind, Kind::Timeout(Phase::Head));
        // The deadline runs from the send, so a loaded machine can spend all of it before the
        // request leaves; then no connection exists. A connection that does exist ends: the
        // client's side closed (EOF, or a reset over the unread request).
        silent.set_nonblocking(true).expect("nonblocking");
        if let Ok((mut peer, _)) = silent.accept() {
            peer.set_nonblocking(false).expect("blocking");
            peer.set_read_timeout(Some(Duration::from_secs(30)))
                .expect("read timeout");
            let mut sink = [0u8; 256];
            let end = loop {
                match peer.read(&mut sink) {
                    Ok(0) => break Ok(()),
                    Ok(_) => {}
                    Err(error) => break Err(error),
                }
            };
            let gone = end
                .as_ref()
                .map_or_else(|e| e.kind() == io::ErrorKind::ConnectionReset, |()| true);
            assert!(gone, "the client left: {end:?}");
        }
    });
}

#[test]
fn a_stalled_body_times_out_as_idle() {
    run(async {
        let timeouts = Timeouts {
            head: Duration::from_secs(30),
            idle: Some(300 * MS),
        };
        let req = get(&server().url("/stall?tag=idle_timeout&head=1")).timeouts(timeouts);
        let res = client().send(req).await.expect("the head arrives");
        assert_eq!(res.status.get(), 200);
        let items = items(res.body).await;
        assert_eq!(items.len(), 1, "one error, then the end: {items:?}");
        let error = items[0].as_ref().expect_err("idle");
        assert_eq!(error.kind, Kind::Timeout(Phase::Idle));
        assert_eq!(server().wait_disconnected("/stall?tag=idle_timeout"), 1);
    });
}

#[test]
fn dropping_the_body_cancels_the_transfer() {
    run(async {
        let req = get(&server().url("/stall?tag=drop_body&head=1"));
        let res = client().send(req).await.expect("the head arrives");
        drop(res);
        assert_eq!(
            server().wait_disconnected("/stall?tag=drop_body"),
            1,
            "the server saw the disconnect"
        );
    });
}

#[test]
fn dropping_the_request_cancels_it() {
    run(async {
        let c = client();
        let mut request = Box::pin(c.send(get(&server().url("/stall?tag=drop_request"))));
        // Pending, until the server has the request: then dropped.
        while server().seen("/stall?tag=drop_request").is_empty() {
            poll_fn(|cx| {
                assert!(request.as_mut().poll(cx).is_pending(), "no answer yet");
                Poll::Ready(())
            })
            .await;
            rt::sleep(MS).await;
        }
        drop(request);
        assert_eq!(server().wait_disconnected("/stall?tag=drop_request"), 1);
    });
}

// ---- Lengths and limits --------------------------------------------------------------------

#[test]
fn a_short_body_is_one_protocol_error() {
    run(async {
        let url = server().url("/short?tag=short&declared=100&sent=10");
        let res = client().send(get(&url)).await.expect("a response");
        let (body, errors) = drain(res.body).await;
        assert!(is_pattern(&body) && body.len() <= 10, "only what was sent");
        let kinds: Vec<_> = errors.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [Kind::Protocol], "exactly one error");
    });
}

#[test]
fn a_long_body_never_passes_its_declared_length() {
    run(async {
        let url = server().url("/long?tag=long&declared=10&sent=100");
        let res = client().send(get(&url)).await.expect("a response");
        let (body, errors) = drain(res.body).await;
        // A stack that stops at `Content-Length` delivers the 10 bytes and ends; one that
        // sees the excess reports it, once.
        assert!(
            is_pattern(&body) && body.len() <= 10,
            "{} bytes",
            body.len()
        );
        assert!(errors.len() <= 1, "{errors:?}");
        assert!(
            errors.iter().all(|e| e.kind == Kind::Protocol),
            "{errors:?}"
        );
    });
}

#[test]
fn max_body_cuts_a_body_that_is_too_long() {
    run(async {
        let c = client_with(|c| c.max_body = NonZeroU64::new(10));
        for chunked in [0, 1] {
            let url = server().url(&format!("/bytes?tag=max_{chunked}&n=100&chunked={chunked}"));
            let error = match c.send(get(&url)).await {
                Err(error) => error,
                Ok(res) => bytes(res.body).await.expect_err("over the limit"),
            };
            assert_eq!(error.kind, Kind::BodyLimit, "chunked={chunked}");
        }
        let res = c
            .send(get(&server().url("/bytes?tag=max_ok&n=10")))
            .await
            .expect("a response");
        assert_eq!(
            bytes(res.body).await.expect("a body").len(),
            10,
            "at the limit is fine"
        );
    });
}

// ---- Redirects -----------------------------------------------------------------------------

#[test]
fn redirects_relative_and_absolute() {
    run(async {
        let c = client();
        let relative = format!("/redirect?tag=rel&to={}", pct("/small?tag=rel_landed"));
        let res = c
            .send(get(&server().url(&relative)))
            .await
            .expect("a response");
        assert_eq!(res.url.path_and_query(), "/small?tag=rel_landed");
        assert_eq!(
            text(bytes(res.body).await.expect("a body")),
            "hello, world\n"
        );

        let target = server().url("/small?tag=abs_landed");
        let absolute = format!("/redirect?tag=abs&status=301&to={}", pct(&target));
        let res = c
            .send(get(&server().url(&absolute)))
            .await
            .expect("a response");
        assert_eq!(res.url.to_string(), target, "the URL after the redirect");

        let chain = server().url("/redirect?tag=chain&hops=4");
        let res = c.send(get(&chain)).await.expect("a response");
        assert_eq!(res.status.get(), 200, "a chain of four hops ends at /small");
    });
}

#[test]
fn credentials_do_not_cross_origins_but_stay_within_one() {
    run(async {
        let c = client();
        let with_credentials = |url: String| {
            let mut req = get(&url).header("x-keep", "visible").expect("a header");
            req.headers
                .insert_sensitive("authorization", "Bearer s3cret")
                .expect("sensitive");
            req.headers
                .insert_sensitive("cookie", "session=s3cret")
                .expect("sensitive");
            req
        };
        let to = pct("/echo?tag=cred_cross");
        let req = with_credentials(
            server().url(&format!("/redirect?tag=cred_cross_hop&cross=1&to={to}")),
        );
        c.send(req).await.expect("a response");
        let seen = &server().seen("/echo?tag=cred_cross")[0];
        assert_eq!(
            seen.header("authorization"),
            None,
            "no credential crossed origins"
        );
        assert_eq!(seen.header("cookie"), None);
        assert_eq!(
            seen.header("x-keep"),
            Some("visible"),
            "other fields follow"
        );

        let to = pct("/echo?tag=cred_same");
        let req = with_credentials(server().url(&format!("/redirect?tag=cred_same_hop&to={to}")));
        c.send(req).await.expect("a response");
        let seen = &server().seen("/echo?tag=cred_same")[0];
        assert_eq!(
            seen.header("authorization"),
            Some("Bearer s3cret"),
            "same origin keeps them"
        );
    });
}

#[test]
fn redirect_status_decides_the_method() {
    run(async {
        let c = client();
        for (status, method, body_len) in [
            (303, "GET", 0),
            (302, "GET", 0),
            (307, "POST", 4),
            (308, "POST", 4),
        ] {
            let tag = format!("status_{status}");
            let to = pct(&format!("/echo?tag={tag}_landed"));
            let url = server().url(&format!("/redirect?tag={tag}&status={status}&to={to}"));
            let res = c.send(post(&url, "body")).await.expect("a response");
            assert_eq!(res.status.get(), 200, "{status}");
            let seen = &server().seen(&format!("/echo?tag={tag}_landed"))[0];
            assert_eq!(
                (seen.method.as_str(), seen.body_len),
                (method, body_len),
                "{status}"
            );
        }
    });
}

#[test]
fn too_many_redirects_and_none_at_all() {
    run(async {
        let limited = client_with(|c| c.redirects = 3);
        let error = limited
            .send(get(&server().url("/redirect?tag=too_many&hops=9")))
            .await
            .expect_err("over the limit");
        assert_eq!(error.kind, Kind::TooManyRedirects);

        let never = client_with(|c| c.redirects = 0);
        let res = never
            .send(get(&server().url("/redirect?tag=zero")))
            .await
            .expect("the 3xx itself");
        assert_eq!(res.status.get(), 302);
        assert_eq!(res.headers.get("location"), Some("/small"));
    });
}

// ---- Connections ---------------------------------------------------------------------------

#[test]
fn connection_close_then_a_fresh_connection() {
    run(async {
        let c = client();
        for _ in 0..2 {
            let res = c
                .send(get(&server().url("/close?tag=close")))
                .await
                .expect("a response");
            assert_eq!(text(bytes(res.body).await.expect("a body")), "closing\n");
        }
        let seen = server().seen("/close?tag=close");
        assert_eq!(seen.len(), 2);
        assert_ne!(
            seen[0].conn, seen[1].conn,
            "a closed connection is not reused"
        );
        let res = c
            .send(get(&server().url("/small?tag=close_after")))
            .await
            .expect("a response");
        assert_eq!(res.status.get(), 200);
    });
}

#[test]
fn a_finished_body_returns_its_connection_for_reuse() {
    // WinHTTP pools connections per process, not per client, so the origin is one no other
    // test can take the idle connection from.
    run(async {
        let c = client();
        for _ in 0..2 {
            let res = c
                .send(get(&server().solo_url("/small?tag=reuse")))
                .await
                .expect("a response");
            bytes(res.body).await.expect("a body");
        }
        let seen = server().seen("/small?tag=reuse");
        assert_eq!(
            seen[0].conn, seen[1].conn,
            "keep-alive reuses the connection"
        );
    });
}

/// How long a raw origin waits on a peer before it gives up: the bound of a broken client,
/// never what a passing test waits for.
const RAW_DEADLINE: Duration = Duration::from_secs(10);

/// Puts the deadline on every read and write of a raw origin's connection.
fn bounded(stream: &TcpStream) {
    stream
        .set_read_timeout(Some(RAW_DEADLINE))
        .expect("read deadline");
    stream
        .set_write_timeout(Some(RAW_DEADLINE))
        .expect("write deadline");
}

/// What the raw origin of [`soak`] saw.
#[derive(Default)]
struct Soaked {
    /// Connections it accepted.
    accepted: AtomicUsize,
    /// Requests that arrived on a connection it had already closed (its write side), after
    /// it told the client so: the client sent into the close. Dropped unanswered.
    late: AtomicUsize,
    /// The body of every request it read, in arrival order.
    bodies: Mutex<Vec<Vec<u8>>>,
    /// Turns the client gave up on at its head deadline (WinHTTP only, see [`soak`]).
    silent: Mutex<Vec<usize>>,
}

/// POST turns against a raw origin that answers each request keep-alive, then closes its end
/// of the connection and only then tells the client so; the client sends its next POST after
/// that, so it never races the close: it finds the connection dead (some stacks notice the
/// FIN, some send into it and resend) and the POST must still be answered, once.
fn soak(turns: usize) -> Arc<Soaked> {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let soaked = Arc::new(Soaked::default());
    let (closed, told) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let accepting = {
        let (soaked, stop) = (Arc::clone(&soaked), Arc::clone(&stop));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                soaked.accepted.fetch_add(1, Ordering::SeqCst);
                let (soaked, closed) = (Arc::clone(&soaked), closed.clone());
                // Ends at the client's close or the deadline; nothing joins it.
                std::thread::spawn(move || serve_once_then_close(&stream, &soaked, &closed));
            }
        })
    };
    run(async {
        let c = client();
        let url = format!("http://{addr}/");
        // WinHTTP can take a request into a kept-alive connection the server is closing and
        // then report nothing at all (old main measured about 1 in 4,000 such sends; outside
        // this crate too). Silence does not prove the server never saw it, so it is not
        // resent: the head deadline ends that turn. The other stacks never go silent.
        let timeouts = Timeouts {
            head: Duration::from_secs(5),
            idle: None,
        };
        for turn in 0..turns {
            let sent = c
                .send(post(&url, format!("turn {turn}")).timeouts(timeouts))
                .await;
            let res = match sent {
                Err(e)
                    if cfg!(all(windows, not(feature = "winsock")))
                        && matches!(e.kind, Kind::Timeout(_)) =>
                {
                    soaked.silent.lock().expect("silent").push(turn);
                    continue;
                }
                sent => sent.unwrap_or_else(|e| panic!("turn {turn} failed: {e}")),
            };
            assert_eq!(
                text(bytes(res.body).await.expect("a body")),
                "ok",
                "turn {turn}"
            );
            told.recv_timeout(RAW_DEADLINE)
                .expect("the origin closed its end after answering");
        }
    });
    stop.store(true, Ordering::SeqCst);
    drop(TcpStream::connect(addr));
    accepting.join().expect("accepting");
    soaked
}

/// One connection of [`soak`]: read a request, answer it, close the write side, say so, and
/// then count a request that still arrives.
fn serve_once_then_close(stream: &TcpStream, soaked: &Soaked, closed: &mpsc::Sender<()>) {
    bounded(stream);
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let Some((_, body)) = read_request(&mut reader) else {
        return;
    };
    soaked.bodies.lock().expect("bodies").push(body);
    if (&*stream)
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .is_err()
        || stream.shutdown(Shutdown::Write).is_err()
        || closed.send(()).is_err()
    {
        return;
    }
    if let Some((_, body)) = read_request(&mut reader) {
        soaked.late.fetch_add(1, Ordering::SeqCst);
        soaked.bodies.lock().expect("bodies").push(body);
    }
}

/// Every turn is answered by a connection of its own (one answer per connection), and a
/// request sent into a closed connection is read once more, on the connection that answers it.
fn assert_each_turn_answered_once(soaked: &Soaked, turns: usize) {
    let late = soaked.late.load(Ordering::SeqCst);
    let bodies = soaked.bodies.lock().expect("bodies");
    let silent_turns = soaked.silent.lock().expect("silent");
    let silent = silent_turns.len();
    assert!(
        silent * 100 <= turns,
        "{silent} of {turns} turns went silent"
    );
    assert_eq!(
        soaked.accepted.load(Ordering::SeqCst),
        turns - silent,
        "connections"
    );
    // A silent turn was read at most once, as a late request (WinHTTP may never have sent it).
    assert_eq!(bodies.len(), turns - silent + late, "requests read");
    for turn in 0..turns {
        let body = format!("turn {turn}").into_bytes();
        let copies = bodies.iter().filter(|seen| **seen == body).count();
        let least = usize::from(!silent_turns.contains(&turn));
        assert!(
            (least..=2).contains(&copies),
            "turn {turn}: {copies} copies"
        );
    }
}

/// A POST sent after the server closed its end of the keep-alive connection succeeds, and
/// the server answers it once.
#[test]
fn a_post_after_the_server_closed_its_connection_succeeds_once() {
    assert_each_turn_answered_once(&soak(2), 2);
}

/// The agent soak as a test: many sequential POST turns, each after the server closed its end
/// of the previous connection. None fails, each is answered once.
#[test]
fn sequential_posts_survive_a_server_that_closes_idle_connections() {
    const TURNS: usize = 300;
    let soaked = soak(TURNS);
    assert_each_turn_answered_once(&soaked, TURNS);
}

/// The head and body of one request.
fn read_request(reader: &mut BufReader<TcpStream>) -> Option<(String, Vec<u8>)> {
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        // The peer closed, or sent nothing within the deadline.
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
        head.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((head, body))
}

/// How a raw origin ends its second request's connection.
enum Lapse {
    /// Closed after the request was read, with no byte of answer.
    Silent,
    /// Closed after the head and part of the body arrived.
    Partway,
}

/// Whether the raw origin takes a second connection for the POST.
#[derive(Clone, Copy, PartialEq)]
enum Second {
    Answers,
    Never,
}

/// What a raw origin and its client did.
struct Lost {
    /// The client's outcome: the final body, or its error.
    outcome: Result<String, Error>,
    /// The requests the origin read, in order.
    read: Vec<(String, Vec<u8>)>,
    /// A second connection reached the origin that never took one.
    unwanted: bool,
}

/// The origin side of [`lost_post`]: stops at the first connection or request that does not
/// come (the client gave up), so it never outlives the test.
fn lose_post(
    listener: &TcpListener,
    lapse: &Lapse,
    second: Second,
    read: &mut Vec<(String, Vec<u8>)>,
) -> Option<()> {
    let (first, _) = listener.accept().ok()?;
    bounded(&first);
    let mut reader = BufReader::new(first.try_clone().ok()?);
    read.push(read_request(&mut reader)?);
    (&first)
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none")
        .ok()?;
    read.push(read_request(&mut reader)?);
    match lapse {
        Lapse::Silent => {}
        Lapse::Partway => (&first)
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab")
            .ok()?,
    }
    first.shutdown(Shutdown::Both).ok()?;
    if second == Second::Answers {
        let (second, _) = listener.accept().ok()?;
        bounded(&second);
        let mut reader = BufReader::new(second.try_clone().ok()?);
        read.push(read_request(&mut reader)?);
        (&second)
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .ok()?;
    }
    Some(())
}

/// A raw origin: it answers a GET keep-alive, reads the POST that follows, ends that connection
/// as `lapse` says, and then (`Second::Answers`) answers the POST's second copy on a new one.
fn lost_post(lapse: Lapse, second: Second, body: impl FnOnce() -> Body) -> Lost {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let spare = listener.try_clone().expect("clone");
    let origin = std::thread::spawn(move || {
        let mut read = Vec::new();
        lose_post(&listener, &lapse, second, &mut read);
        read
    });
    let outcome = run(async {
        let c = client();
        let url = format!("http://{addr}/");
        let first = c.send(get(&url)).await.expect("the first response");
        assert_eq!(
            text(bytes(first.body).await.expect("a body")),
            "one",
            "the first response"
        );
        let sent = c.send(post(&url, body())).await;
        match sent {
            Ok(res) => bytes(res.body).await.map(text),
            Err(error) => Err(error),
        }
    });
    // The origin may still wait in `accept` for a second connection the client never made:
    // this one wakes it, and it ends at the first read.
    if second == Second::Answers {
        drop(TcpStream::connect(addr));
    }
    // Nothing waits behind `accept`: the client failed after it had tried everything.
    spare.set_nonblocking(true).expect("nonblocking");
    let unwanted = second == Second::Never && spare.accept().is_ok();
    Lost {
        outcome,
        read: origin.join().expect("origin"),
        unwanted,
    }
}

/// A POST lost on a reused connection before any response byte never reached its processing
/// (the server closed an idle connection as it arrived): it goes again on a fresh one, whole.
#[test]
fn a_post_lost_on_a_reused_connection_is_sent_again() {
    let lost = lost_post(Lapse::Silent, Second::Answers, || Body::full("payload"));
    assert_eq!(lost.outcome.expect("answered the second time"), "ok");
    assert_eq!(
        lost.read[1], lost.read[2],
        "the same request, body included"
    );
    assert_eq!(lost.read[2].1, b"payload");
}

/// Once response bytes arrived the server acted: the POST is an error, never a second send.
#[test]
fn a_post_answered_in_part_is_not_sent_again() {
    let lost = lost_post(Lapse::Partway, Second::Never, || Body::full("payload"));
    lost.outcome.expect_err("the answer broke off");
    assert_eq!(lost.read.len(), 2);
    assert!(!lost.unwanted, "no second connection carried it");
}

/// A streamed body is gone once it was polled: its POST is not sent again.
#[test]
fn a_streamed_post_lost_on_a_reused_connection_is_not_sent_again() {
    let lost = lost_post(Lapse::Silent, Second::Never, || {
        Yielding::body(&["pay", "load"], Some(7))
    });
    lost.outcome.expect_err("lost with the body spent");
    assert_eq!(lost.read[1].1, b"payload");
    assert!(!lost.unwanted, "no second connection carried it");
}

#[test]
fn a_refused_connection_is_a_connect_error() {
    run(async {
        let closed = TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr");
        let error = client()
            .send(get(&format!("http://{closed}/")))
            .await
            .expect_err("refused");
        assert_eq!(error.kind, Kind::Connect);
    });
}

#[test]
fn a_slow_reader_gets_every_byte_of_four_mebibytes() {
    run(async {
        let res = client()
            .send(get(&server().url("/bytes?tag=slow&n=4194304")))
            .await
            .expect("a response");
        let mut body = res.body;
        let (mut all, mut chunks) = (Vec::new(), 0);
        while let Some(chunk) = next(&mut body).await {
            all.extend_from_slice(&chunk.expect("a chunk"));
            chunks += 1;
            if chunks % 4 == 0 {
                // A consumer that takes its time: the transport must hold the rest back.
                rt::sleep(MS).await;
            }
        }
        assert_eq!(all.len(), 4 << 20);
        assert!(is_pattern(&all), "no byte lost, repeated or reordered");
    });
}

#[test]
fn many_concurrent_requests_on_one_client() {
    run(async {
        let c = client();
        let requests: Vec<Pin<Box<dyn Future<Output = Vec<u8>>>>> = (0..32)
            .map(|i| {
                let c = c.clone();
                Box::pin(async move {
                    let url = if i % 2 == 0 {
                        server().url(&format!("/bytes?tag=many_{i}&n={}", 1000 + i))
                    } else {
                        server().url(&format!("/sse?tag=many_{i}&n=3&gap_ms=10"))
                    };
                    let res = c.send(get(&url)).await.expect("a response");
                    bytes(res.body).await.expect("a body")
                }) as Pin<Box<dyn Future<Output = Vec<u8>>>>
            })
            .collect();
        for (i, body) in join_all(requests).await.into_iter().enumerate() {
            if i % 2 == 0 {
                assert!(body.len() == 1000 + i && is_pattern(&body), "request {i}");
            } else {
                assert_eq!(
                    text(body),
                    "data: 0\n\ndata: 1\n\ndata: 2\n\n",
                    "request {i}"
                );
            }
        }
    });
}

// ---- WebSocket -----------------------------------------------------------------------------

#[test]
fn websocket_echo() {
    run(async {
        let Some(mut socket) = upgrade(&client(), "/ws?tag=ws").await else {
            return;
        };

        socket
            .send(Message::Text("hello".into()))
            .await
            .expect("sent");
        match next(&mut socket).await {
            Some(Ok(Message::Text(text))) => assert_eq!(text, "hello"),
            other => panic!("expected the echoed text, got {other:?}"),
        }

        for len in [1, 125, 126, 70_000] {
            let payload: Bytes = (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>().into();
            socket
                .send(Message::Binary(payload.clone()))
                .await
                .expect("sent");
            match next(&mut socket).await {
                Some(Ok(Message::Binary(echo))) => assert!(echo == payload, "{len} bytes echoed"),
                other => panic!("expected {len} echoed bytes, got {other:?}"),
            }
        }

        let close = Close {
            code: NonZeroU16::new(1000).expect("nonzero"),
            reason: "bye".into(),
        };
        socket
            .send(Message::Close(Some(close.clone())))
            .await
            .expect("sent");
        match next(&mut socket).await {
            Some(Ok(Message::Close(Some(echo)))) => assert_eq!(echo, close),
            other => panic!("expected the echoed close, got {other:?}"),
        }
        assert!(
            next(&mut socket).await.is_none(),
            "the stream ends after the close"
        );
    });
}

#[test]
fn a_websocket_upgrade_that_is_refused_is_an_error() {
    run(async {
        let c = client();
        // Only a stack that upgrades can refuse one: `Unsupported` is not a refusal.
        if upgrade(&c, "/ws?tag=ws_refused_probe").await.is_none() {
            return;
        }
        let refused = c
            .websocket(get(&server().url("/small?tag=ws_refused")))
            .await
            .expect_err("a 200 is not an upgrade");
        assert_ne!(refused.kind, Kind::Unsupported, "{refused}");
    });
}

#[test]
fn a_websocket_survives_a_split_and_a_slow_receiver() {
    run(async {
        let Some(mut socket) = upgrade(&client(), "/ws?tag=ws_split").await else {
            return;
        };
        // Many messages in flight before the first is read.
        for i in 0..50 {
            socket
                .send(Message::Text(format!("message {i}").into()))
                .await
                .expect("sent");
        }
        let (mut tx, mut rx) = socket.split();
        for i in 0..50 {
            match next(&mut rx).await {
                Some(Ok(Message::Text(text))) => assert_eq!(text, format!("message {i}").as_str()),
                other => panic!("expected message {i}, got {other:?}"),
            }
        }
        tx.send(Message::Text("last".into())).await.expect("sent");
        assert!(matches!(next(&mut rx).await, Some(Ok(Message::Text(_)))));
    });
}
