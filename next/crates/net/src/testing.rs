//! A scripted [`Transport`] for tests: replies are queued, requests are recorded.
//!
//! [`MockTransport`] is a handle: keep a clone to script replies and inspect what was sent after
//! handing another clone to [`Client::with_transport`](crate::Client::with_transport).

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use crate::{
    Body, BoxFuture, Bytes, Error, Headers, Kind, Method, Request, Response, Status, Transport,
    Url, Version,
};

/// How a scripted body ends once its chunks are delivered.
#[derive(Clone, Copy, Debug)]
enum Ending {
    End,
    Fail(Error),
    Pending,
}

/// One scripted reply: a response head and body, or a failure of `send` itself.
#[derive(Debug)]
pub struct Reply {
    failure: Option<Error>,
    status: Status,
    version: Version,
    headers: Headers,
    chunks: Vec<Bytes>,
    ending: Ending,
    declared: Option<u64>,
    hang: bool,
}

impl Reply {
    /// A reply with `status`, HTTP/1, no headers and an empty body.
    ///
    /// # Panics
    ///
    /// Panics if `status` is not in `100..=999`; this is a test double.
    pub fn new(status: u16) -> Self {
        let status = Status::try_from(status)
            .unwrap_or_else(|_| panic!("mock: invalid status {status}, expected 100..=999"));
        Self {
            failure: None,
            status,
            version: Version::Http1,
            headers: Headers::new(),
            chunks: Vec::new(),
            ending: Ending::End,
            declared: None,
            hang: false,
        }
    }

    /// A reply that makes `send` itself fail with `error`.
    pub fn err(error: Error) -> Self {
        Self {
            failure: Some(error),
            ..Self::new(200)
        }
    }

    /// A `200` event-stream reply whose body is `events` in one chunk.
    pub fn sse(events: &str) -> Self {
        Self::new(200)
            .header("content-type", "text/event-stream")
            .chunk(Bytes::copy_from_slice(events.as_bytes()))
    }

    /// Appends a response header.
    ///
    /// # Panics
    ///
    /// Panics if `name` or `value` is not a valid header field; this is a test double.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .append(name, value)
            .unwrap_or_else(|e| panic!("mock: invalid header {name:?}: {e}"));
        self
    }

    /// Sets the protocol version reported by the response.
    #[must_use]
    pub fn version(mut self, version: Version) -> Self {
        self.version = version;
        self
    }

    /// Appends one body chunk, delivered in order. Empty chunks are skipped.
    #[must_use]
    pub fn chunk(mut self, chunk: impl Into<Bytes>) -> Self {
        let chunk = chunk.into();
        if !chunk.is_empty() {
            self.chunks.push(chunk);
        }
        self
    }

    /// After the chunks, the body yields `error` once and then ends.
    #[must_use]
    pub fn fail(mut self, error: Error) -> Self {
        self.ending = Ending::Fail(error);
        self
    }

    /// Declares `len` as the body length, whatever the chunks add up to (for short and long
    /// body tests). Without it the length is the chunks' total when the body ends normally.
    #[must_use]
    pub fn declared(mut self, len: u64) -> Self {
        self.declared = Some(len);
        self
    }

    /// A reply whose `send` never resolves (for head timeout and cancellation tests).
    pub fn hang() -> Self {
        Self {
            hang: true,
            ..Self::new(200)
        }
    }

    /// After the chunks, the body stays pending forever (for cancellation tests).
    #[must_use]
    pub fn pending(mut self) -> Self {
        self.ending = Ending::Pending;
        self
    }
}

/// A request as the transport saw it.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The request method.
    pub method: Method,
    /// The request URL.
    pub url: Url,
    /// The request headers.
    pub headers: Headers,
    /// The body when it is replayable (empty or in memory); `None` for a streaming body.
    pub body: Option<Bytes>,
}

#[derive(Debug, Default)]
struct State {
    replies: VecDeque<Reply>,
    seen: Vec<Seen>,
}

/// A [`Transport`] that answers from a script and records every request.
///
/// Clones share one script and one record. With no reply left, `send` fails with
/// [`Kind::Connect`].
#[derive(Clone, Debug, Default)]
pub struct MockTransport {
    state: Arc<Mutex<State>>,
}

impl MockTransport {
    /// A transport with an empty script.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `reply` after those already scripted.
    pub fn push(&self, reply: Reply) -> &Self {
        self.lock().replies.push_back(reply);
        self
    }

    /// The requests seen so far, oldest first.
    pub fn requests(&self) -> Vec<Seen> {
        self.lock().seen.clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Transport for MockTransport {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let Request {
            method,
            url,
            headers,
            body,
            ..
        } = request;
        let seen = Seen {
            method,
            url: url.clone(),
            headers,
            body: replay(body),
        };
        let mut state = self.lock();
        state.seen.push(seen);
        let result = match state.replies.pop_front() {
            None => Err(Error::new(Kind::Connect, "mock: no reply scripted")),
            Some(Reply {
                failure: Some(error),
                ..
            }) => Err(error),
            Some(Reply { hang: true, .. }) => return Box::pin(std::future::pending()),
            Some(reply) => Ok(reply.into_response(url)),
        };
        Box::pin(std::future::ready(result))
    }
}

/// The bytes of a replayable body, read without waiting; `None` for a streaming body.
fn replay(body: Body) -> Option<Bytes> {
    if !body.is_replayable() {
        return None;
    }
    let mut body = std::pin::pin!(body);
    match futures_core::Stream::poll_next(body.as_mut(), &mut Context::from_waker(Waker::noop())) {
        Poll::Ready(Some(Ok(bytes))) => Some(bytes),
        Poll::Ready(None) => Some(Bytes::new()),
        _ => None,
    }
}

impl Reply {
    fn into_response(self, url: Url) -> Response {
        let len = self.declared.or_else(|| {
            matches!(self.ending, Ending::End)
                .then(|| self.chunks.iter().map(|c| c.len() as u64).sum())
        });
        let stream = Chunks {
            chunks: self.chunks.into(),
            ending: self.ending,
        };
        Response {
            status: self.status,
            version: self.version,
            url,
            headers: self.headers,
            body: Body::from_stream(stream, len),
        }
    }
}

/// The scripted body: the chunks, then the ending.
struct Chunks {
    chunks: VecDeque<Bytes>,
    ending: Ending,
}

impl futures_core::Stream for Chunks {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(chunk) = self.chunks.pop_front() {
            return Poll::Ready(Some(Ok(chunk)));
        }
        match self.ending {
            Ending::End => Poll::Ready(None),
            Ending::Fail(error) => {
                self.ending = Ending::End;
                Poll::Ready(Some(Err(error)))
            }
            Ending::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::Arc,
        task::{Wake, Waker},
        thread::{self, Thread},
    };

    use futures_core::Stream;

    use super::*;
    use crate::Code;

    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
            thread::park();
        }
    }

    fn next(body: &mut Pin<Box<Body>>) -> Option<Result<Bytes, Error>> {
        block_on(std::future::poll_fn(|cx| body.as_mut().poll_next(cx)))
    }

    fn get(url: &str) -> Request {
        Request::get(url).expect("valid request")
    }

    #[test]
    fn replies_are_consumed_in_order() {
        let mock = MockTransport::new();
        mock.push(Reply::new(200).chunk("one"))
            .push(Reply::new(404).version(Version::Http2));
        let first = block_on(mock.send(get("http://a.test/"))).expect("first");
        let second = block_on(mock.send(get("http://a.test/"))).expect("second");
        assert_eq!(first.status.get(), 200);
        assert_eq!(first.body.len(), Some(3));
        assert_eq!(second.status.get(), 404);
        assert_eq!(second.version, Version::Http2);
        assert_eq!(second.body.len(), Some(0));
    }

    #[test]
    fn no_reply_scripted_is_a_connect_error() {
        let mock = MockTransport::new();
        let error = block_on(mock.send(get("http://a.test/"))).expect_err("error");
        assert_eq!(error.kind, Kind::Connect);
        assert_eq!(error.ctx, "mock: no reply scripted");
        assert_eq!(mock.requests().len(), 1);
    }

    #[test]
    fn requests_are_recorded_through_a_clone() {
        let mock = MockTransport::new();
        let handed_over = mock.clone();
        mock.push(Reply::new(204)).push(Reply::new(204));
        let post = Request::post("http://a.test/x?q=1", "payload")
            .and_then(|r| r.header("x-test", "yes"))
            .expect("valid request");
        drop(block_on(handed_over.send(post)));
        let stream = Body::from_stream(
            Chunks {
                chunks: VecDeque::new(),
                ending: Ending::End,
            },
            None,
        );
        let mut streaming = get("http://a.test/s");
        streaming.body = stream;
        drop(block_on(handed_over.send(streaming)));

        let seen = mock.requests();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].method, Method::Post);
        assert_eq!(seen[0].url.path_and_query(), "/x?q=1");
        assert_eq!(seen[0].headers.get("x-test"), Some("yes"));
        assert_eq!(seen[0].body.as_deref(), Some(&b"payload"[..]));
        assert!(seen[1].body.is_none());
    }

    #[test]
    fn chunks_then_failure_then_end() {
        let error = Error::new(Kind::Protocol, "mock: cut");
        let mock = MockTransport::new();
        mock.push(
            Reply::new(200)
                .chunk("ab")
                .chunk("")
                .chunk("cd")
                .fail(error),
        );
        let response = block_on(mock.send(get("http://a.test/"))).expect("head");
        assert_eq!(response.body.len(), None);
        let mut body = Box::pin(response.body);
        assert_eq!(
            next(&mut body).and_then(Result::ok),
            Some(Bytes::from_static(b"ab"))
        );
        assert_eq!(
            next(&mut body).and_then(Result::ok),
            Some(Bytes::from_static(b"cd"))
        );
        assert_eq!(next(&mut body).expect("error item").err(), Some(error));
        assert!(next(&mut body).is_none());
    }

    #[test]
    fn err_reply_fails_send() {
        let error = Error {
            kind: Kind::Tls,
            code: Code::Os(7),
            ctx: "mock: tls",
        };
        let mock = MockTransport::new();
        mock.push(Reply::err(error));
        assert_eq!(
            block_on(mock.send(get("http://a.test/"))).err(),
            Some(error)
        );
    }

    #[test]
    fn sse_reply_has_the_event_stream_head() {
        let mock = MockTransport::new();
        mock.push(Reply::sse("data: hi\n\n"));
        let response = block_on(mock.send(get("http://a.test/"))).expect("head");
        assert_eq!(
            response.headers.get("content-type"),
            Some("text/event-stream")
        );
        assert_eq!(response.body.len(), Some(10));
    }

    #[test]
    fn pending_body_never_ends_and_drops_cleanly() {
        let mock = MockTransport::new();
        mock.push(Reply::new(200).chunk("x").pending());
        let response = block_on(mock.send(get("http://a.test/"))).expect("head");
        let mut body = Box::pin(response.body);
        assert!(next(&mut body).is_some());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(body.as_mut().poll_next(&mut cx).is_pending());
        drop(body);
    }

    #[test]
    #[should_panic(expected = "invalid status")]
    fn invalid_status_panics() {
        let _ = Reply::new(5);
    }
}
