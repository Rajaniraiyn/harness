//! The policy layer over one [`Transport`]: validation, deadlines, redirects, body guards.

use std::{
    fmt,
    future::{Future, poll_fn},
    io, mem,
    num::NonZeroU64,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;
use rt::{Qos, Timer};

use crate::{
    Body, BoxFuture, Bytes, Code, Config, Error, Headers, Kind, Method, Phase, Request, Response,
    Transport, redirect, ws,
};

/// An HTTP client: the policy layer (redirects, timeouts, declared lengths, credential
/// stripping) over one [`Transport`].
///
/// Cloning is cheap and shares the transport and configuration. It is `Send + Sync`.
#[derive(Clone)]
pub struct Client {
    transport: Arc<dyn Transport>,
    config: Arc<Config>,
}

impl Client {
    /// A client over the OS stack; it opens nothing yet.
    ///
    /// The stack is WinHTTP on Windows (the crate's own Winsock stack with the `winsock`
    /// feature), URLSession on Apple, libcurl on Linux, and HttpEngine on Android once the
    /// host is registered (libcurl otherwise).
    ///
    /// On Linux and Android the client's deadlines are rt timers, which need a driven epoll
    /// set (inside `rt::block_on`, or after an embedder's `rt::epoll::claim`): a request
    /// started elsewhere fails with [`Kind::Unsupported`] instead of hanging.
    ///
    /// # Errors
    ///
    /// The OS stack is unavailable, for example a missing libcurl.
    pub fn new(config: Config) -> Result<Self, Error> {
        Ok(Self {
            transport: crate::os::transport(&config)?,
            config: Arc::new(config),
        })
    }

    /// A client over `transport`, for tests, recorders, tunnels and other stacks.
    pub fn with_transport(config: Config, transport: impl Transport) -> Self {
        Self {
            transport: Arc::new(transport),
            config: Arc::new(config),
        }
    }

    /// The configuration this client was built with.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Sends `request` and resolves with the final response head; the body streams on.
    ///
    /// The policy, in order:
    ///
    /// - **Validation.** `Host`, `Content-Length`, `Transfer-Encoding` and `Connection` are
    ///   the engine's: a request that sets one is [`Kind::Invalid`]. A streaming body that
    ///   declares a length is checked against the bytes it yields (a mismatch fails the
    ///   transport's read of the body with [`Kind::Protocol`]).
    /// - **Head deadline.** Every hop must deliver its head within `Timeouts::head`, else
    ///   [`Kind::Timeout`]`(`[`Phase::Head`]`)` and the transfer is cancelled.
    /// - **Redirects**, at most `Config::redirects` hops (`0` returns the 3xx). 301, 302
    ///   and 303 become `GET` as browsers do; 307 and 308 keep the method but only for a
    ///   body that can be sent again, otherwise the 3xx is returned. A hop to another
    ///   origin drops `Authorization`, `Cookie`, `Proxy-Authorization`, the API-key
    ///   headers and every value marked sensitive. An unusable `Location` returns the 3xx.
    /// - **The body guard.** The response body fails with
    ///   [`Kind::Timeout`]`(`[`Phase::Idle`]`)` when `Timeouts::idle` passes while the
    ///   consumer waits for bytes (time the consumer spends away does not count), with
    ///   [`Kind::Protocol`] once when it is shorter or longer than its declared length, and
    ///   with [`Kind::BodyLimit`] past `Config::max_body`; each ends the stream and cancels
    ///   the transfer.
    ///
    /// The deadlines share one rt timer per request, created when first needed. Dropping the
    /// future cancels the request.
    ///
    /// # Errors
    ///
    /// The transport's errors, plus [`Kind::Invalid`], head timeouts,
    /// [`Kind::TooManyRedirects`], and a refused timer: [`Kind::Unsupported`] when the OS
    /// stack has no timers to give (Linux without a driven epoll set), [`Kind::Io`]
    /// otherwise, both with the context `"timer"`. A timer is never a panic.
    pub fn send(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<Response, Error>> + Send + 'static + use<> {
        let transport = Arc::clone(&self.transport);
        let config = Arc::clone(&self.config);
        async move { run(&*transport, &config, request).await }
    }

    /// Opens a WebSocket with `request`, an upgrade request with `GET`.
    ///
    /// Validation and the head deadline are those of [`send`](Self::send) (the deadline
    /// covers the whole upgrade); a redirect is not followed.
    ///
    /// # Errors
    ///
    /// The transport's errors; `Unsupported` when the transport has no WebSocket;
    /// [`Kind::Invalid`] for a method other than `GET`; a head timeout; a refused timer as
    /// for [`send`](Self::send).
    pub fn websocket(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<ws::WebSocket, Error>> + Send + 'static + use<> {
        let transport = Arc::clone(&self.transport);
        let config = Arc::clone(&self.config);
        async move {
            if request.method != Method::Get {
                return Err(Error::new(Kind::Invalid, "websocket method"));
            }
            validate(&request.headers)?;
            let mut deadline = Deadline::new(config.qos);
            let at = Instant::now().checked_add(request.timeouts.head);
            within(|| transport.websocket(request), &mut deadline, at).await
        }
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The header names the engine owns: a request that sets one is invalid.
const ENGINE_OWNED: [&str; 4] = ["host", "content-length", "transfer-encoding", "connection"];

fn validate(headers: &Headers) -> Result<(), Error> {
    if headers.iter().any(|(name, _)| ENGINE_OWNED.contains(&name)) {
        return Err(Error::new(Kind::Invalid, "engine-owned header"));
    }
    Ok(())
}

/// The redirect loop: one transport hop per turn, each raced against the head deadline.
async fn run(
    transport: &dyn Transport,
    config: &Config,
    request: Request,
) -> Result<Response, Error> {
    validate(&request.headers)?;
    let Request {
        mut method,
        mut url,
        mut headers,
        body,
        timeouts,
    } = request;
    let mut replayable = body.is_replayable();
    let mut body = match body.len() {
        Some(len) if !replayable => Body::from_stream(Guard::new(body, None, None), Some(len)),
        _ => body,
    };
    let mut deadline = Deadline::new(config.qos);
    let mut hops = 0;
    loop {
        let at = Instant::now().checked_add(timeouts.head);
        let hop = Request {
            method,
            url: url.clone(),
            headers: headers.clone(),
            // A streaming body goes with its one hop; `replayable` then ends the loop on a 307.
            body: body.replica().unwrap_or_else(|| mem::take(&mut body)),
            timeouts,
        };
        let response = within(|| transport.send(hop), &mut deadline, at).await?;
        let next = match redirect::next(config.redirects, hops, method, &url, &response) {
            // A hop that keeps the method needs a body that can be sent again.
            redirect::Next::Follow { get: false, .. } if !replayable => redirect::Next::Return,
            next => next,
        };
        match next {
            redirect::Next::Return => {
                return Ok(guarded(response, timeouts.idle, config.max_body, deadline));
            }
            redirect::Next::TooMany => {
                return Err(Error::new(Kind::TooManyRedirects, "redirects"));
            }
            redirect::Next::Follow { to, get } => {
                drop(response);
                if get {
                    method = Method::Get;
                    body = Body::empty();
                    replayable = true;
                    for name in redirect::BODY_HEADERS {
                        headers.remove(name);
                    }
                }
                if !url.origin_eq(&to) {
                    headers.strip_credentials();
                }
                url = to;
                hops += 1;
            }
        }
    }
}

/// Races the hop `start` makes against the head deadline `at` (`None`: no limit); losing drops
/// the hop, which cancels the transfer. The deadline is absolute: the hop is not even created
/// once `at` has passed, it is not polled again past it, and a head observed at or after `at`
/// loses, so an executor that polls late cannot hand a late head the win.
async fn within<T>(
    start: impl FnOnce() -> BoxFuture<'static, Result<T, Error>>,
    deadline: &mut Deadline,
    at: Option<Instant>,
) -> Result<T, Error> {
    const TIMEOUT: Error = Error::new(Kind::Timeout(Phase::Head), "head");
    if at.is_some_and(|at| Instant::now() >= at) {
        return Err(TIMEOUT);
    }
    let mut hop = start();
    poll_fn(|cx| {
        let Some(at) = at else {
            return hop.as_mut().poll(cx);
        };
        if Instant::now() >= at {
            return Poll::Ready(Err(TIMEOUT));
        }
        if let Poll::Ready(result) = hop.as_mut().poll(cx) {
            return Poll::Ready(if Instant::now() < at {
                result
            } else {
                Err(TIMEOUT)
            });
        }
        deadline
            .poll_until(cx, at)
            .map(|reached| reached.and(Err(TIMEOUT)))
    })
    .await
}

/// Wraps the response body in its guard when there is something to guard.
fn guarded(
    mut response: Response,
    idle: Option<Duration>,
    max: Option<NonZeroU64>,
    deadline: Deadline,
) -> Response {
    let len = response.body.len();
    let idle = idle.map(|limit| Idle {
        limit,
        deadline,
        since: None,
    });
    // An in-memory body needs the guard only to refuse one over the limit (no copy either way).
    let over = max.zip(len).is_some_and(|(max, len)| len > max.get());
    let streaming = !response.body.is_replayable();
    if over || (streaming && (idle.is_some() || max.is_some() || len.is_some())) {
        let guard = Guard::new(
            mem::take(&mut response.body),
            idle,
            max.map(NonZeroU64::get),
        );
        response.body = Body::from_stream(guard, len);
    }
    response
}

/// One rt timer for all of a request's deadlines, created when first needed and then
/// re-aimed: a timer the OS refuses is an [`Error`], never a panic (unlike `rt::Sleep`).
struct Deadline {
    qos: Qos,
    armed: Option<Armed>,
}

struct Armed {
    timer: Timer,
    signal: Arc<Signal>,
    /// The deadline the OS timer is set to; `None` once it has fired.
    at: Option<Instant>,
}

#[derive(Default)]
struct Signal {
    waker: AtomicWaker,
    fired: AtomicBool,
}

impl Deadline {
    const fn new(qos: Qos) -> Self {
        Self { qos, armed: None }
    }

    /// `Ready(Ok(()))` once `at` has passed, else `Pending` with the task woken at `at` or
    /// earlier (an earlier fire only re-aims the timer, once per idle period).
    fn poll_until(&mut self, cx: &mut Context<'_>, at: Instant) -> Poll<Result<(), Error>> {
        if Instant::now() >= at {
            return Poll::Ready(Ok(()));
        }
        let armed = match &mut self.armed {
            Some(armed) => armed,
            empty => empty.insert(Armed::new(self.qos)?),
        };
        // Registered before the timer is aimed, then rechecked: no lost wake.
        armed.signal.waker.register(cx.waker());
        if armed.signal.fired.swap(false, Ordering::AcqRel) {
            armed.at = None;
        }
        if armed.at.is_none_or(|aimed| aimed > at) {
            armed.timer.set(at);
            armed.at = Some(at);
        }
        if Instant::now() >= at {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

impl Armed {
    fn new(qos: Qos) -> Result<Self, Error> {
        let signal = Arc::new(Signal::default());
        let fire = Arc::clone(&signal);
        let timer = Timer::new(qos, move || {
            fire.fired.store(true, Ordering::Release);
            fire.waker.wake();
        })
        .map_err(|e| Error {
            kind: if e.kind() == io::ErrorKind::Unsupported {
                Kind::Unsupported
            } else {
                Kind::Io
            },
            code: e.raw_os_error().map_or(Code::None, Code::Os),
            ctx: "timer",
        })?;
        Ok(Self {
            timer,
            signal,
            at: None,
        })
    }
}

/// The idle limit of a body: counted from when the consumer starts waiting for bytes.
struct Idle {
    limit: Duration,
    deadline: Deadline,
    /// When the consumer began waiting; cleared by every chunk.
    since: Option<Instant>,
}

/// A body under the client's policy: declared length, size limit and idle limit.
///
/// The idle clock runs only while a poll answers `Pending`, so a consumer that is busy (or a
/// producer that is paused because the consumer is behind) never times out: a paused exchange
/// holds bytes, so the consumer's poll is `Ready`. It reads the clock once per wait, and the
/// timer keeps its aim until it fires, so a stream of chunks costs no timer calls.
struct Guard {
    inner: Body,
    seen: u64,
    len: Option<u64>,
    max: Option<u64>,
    idle: Option<Idle>,
    /// A failure known before the first byte, delivered by the first poll.
    failure: Option<Error>,
}

impl Guard {
    fn new(inner: Body, idle: Option<Idle>, max: Option<u64>) -> Self {
        let len = inner.len();
        let failure = len
            .zip(max)
            .is_some_and(|(len, max)| len > max)
            .then_some(Error::new(Kind::BodyLimit, "body exceeds the limit"));
        Self {
            inner,
            seen: 0,
            len,
            max,
            idle,
            failure,
        }
    }

    /// Ends the stream with `error`: cancels the transfer and fuses the guard.
    fn fail(&mut self, error: Error) -> Poll<Option<Result<Bytes, Error>>> {
        self.inner = Body::empty();
        self.len = None;
        self.idle = None;
        Poll::Ready(Some(Err(error)))
    }

    fn wait(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, Error>>> {
        let Some(idle) = &mut self.idle else {
            return Poll::Pending;
        };
        let since = *idle.since.get_or_insert_with(Instant::now);
        let Some(at) = since.checked_add(idle.limit) else {
            return Poll::Pending;
        };
        match idle.deadline.poll_until(cx, at) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => self.fail(Error::new(Kind::Timeout(Phase::Idle), "body")),
            Poll::Ready(Err(error)) => self.fail(error),
        }
    }
}

impl futures_core::Stream for Guard {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(error) = this.failure.take() {
            return this.fail(error);
        }
        match futures_core::Stream::poll_next(Pin::new(&mut this.inner), cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.seen += chunk.len() as u64;
                if let Some(idle) = &mut this.idle {
                    idle.since = None;
                }
                if this.len.is_some_and(|len| this.seen > len) {
                    this.fail(Error::new(Kind::Protocol, "body longer than declared"))
                } else if this.max.is_some_and(|max| this.seen > max) {
                    this.fail(Error::new(Kind::BodyLimit, "body exceeds the limit"))
                } else {
                    Poll::Ready(Some(Ok(chunk)))
                }
            }
            Poll::Ready(Some(Err(error))) => this.fail(error),
            Poll::Ready(None) if this.len.is_some_and(|len| this.seen < len) => {
                this.fail(Error::new(Kind::Protocol, "body shorter than declared"))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => this.wait(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
        thread::{self, Thread},
    };

    use super::*;
    use crate::{Body, BoxFuture, Headers, Kind, Status, Version};

    struct Unparker(Thread);

    impl Wake for Unparker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unparker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
            thread::park();
        }
    }

    struct Fixed;

    impl Transport for Fixed {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            Box::pin(async move {
                Ok(Response {
                    status: Status::try_from(204)?,
                    version: Version::Http1,
                    url: request.url,
                    headers: Headers::new(),
                    body: Body::from("ok"),
                })
            })
        }
    }

    #[test]
    fn send_goes_through_the_transport() {
        let client = Client::with_transport(Config::default(), Fixed);
        let future = client.send(Request::get("https://example.com/a").unwrap());
        drop(client);
        let response = block_on(future).unwrap();
        assert_eq!(response.status.get(), 204);
        assert_eq!(response.url.host(), "example.com");
        assert!(response.body.is_replayable());
    }

    /// Counts the hops it is asked to start.
    struct Counting(Arc<std::sync::atomic::AtomicUsize>);

    impl Transport for Counting {
        fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Fixed.send(request)
        }
    }

    #[test]
    fn an_expired_head_budget_never_starts_the_request() {
        let starts = Arc::default();
        let client = Client::with_transport(Config::default(), Counting(Arc::clone(&starts)));
        let timeouts = crate::Timeouts {
            head: Duration::ZERO,
            idle: None,
        };
        let mut request = Request::get("https://example.com/")
            .unwrap()
            .timeouts(timeouts);
        request.method = Method::Post;
        let error = block_on(client.send(request)).unwrap_err();
        assert_eq!(error.kind, Kind::Timeout(Phase::Head));
        assert_eq!(
            starts.load(Ordering::SeqCst),
            0,
            "the transport saw nothing"
        );
    }

    #[test]
    fn websocket_defaults_to_unsupported() {
        let client = Client::with_transport(Config::default(), Fixed);
        let error =
            block_on(client.websocket(Request::get("https://example.com/").unwrap())).unwrap_err();
        assert_eq!(error.kind, Kind::Unsupported);
    }

    #[test]
    fn client_is_shared_state() {
        fn check<T: Clone + Send + Sync>() {}
        check::<Client>();
        let client = Client::with_transport(Config::default(), Fixed);
        assert!(format!("{client:?}").starts_with("Client { config"));
        let copy = client.clone();
        drop(client);
        assert_eq!(copy.config().redirects, 10);
    }

    /// The idle guard over a real exchange, whose producer the test drives.
    mod idle {
        use std::sync::Mutex;

        use super::*;
        use crate::{
            Timeouts,
            exchange::{self, BodySender, Event, Head, Pushed},
        };

        #[derive(Clone, Default)]
        struct Feed {
            sender: Arc<Mutex<Option<BodySender>>>,
            events: Arc<Mutex<Vec<Event>>>,
        }

        impl Transport for Feed {
            fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
                let events = Arc::clone(&self.events);
                let (tx, pending) = exchange::channel(request.method, move |event| {
                    events.lock().unwrap().push(event);
                });
                let head = Head {
                    status: Status::try_from(200).unwrap(),
                    version: Version::Http1,
                    url: request.url,
                    headers: Headers::new(),
                };
                *self.sender.lock().unwrap() = Some(tx.head(head));
                Box::pin(pending)
            }
        }

        fn open(idle_ms: u64) -> (Feed, Body) {
            let feed = Feed::default();
            let client = Client::with_transport(Config::default(), feed.clone());
            let timeouts = Timeouts {
                head: Duration::from_secs(5),
                idle: Some(Duration::from_millis(idle_ms)),
            };
            let request = Request::get("http://a.test/").unwrap().timeouts(timeouts);
            let response = rt::block_on(client.send(request)).unwrap();
            (feed, response.body)
        }

        fn next(body: &mut Body) -> Option<Result<Bytes, Error>> {
            rt::block_on(std::future::poll_fn(|cx| {
                futures_core::Stream::poll_next(Pin::new(&mut *body), cx)
            }))
        }

        #[test]
        fn fires_while_the_consumer_waits_and_cancels() {
            let (feed, mut body) = open(60);
            let started = Instant::now();
            let error = next(&mut body).unwrap().unwrap_err();
            assert_eq!(error.kind, Kind::Timeout(Phase::Idle));
            assert!(started.elapsed() >= Duration::from_millis(60));
            assert!(next(&mut body).is_none());
            assert_eq!(*feed.events.lock().unwrap(), [Event::Cancel]);
        }

        #[test]
        fn does_not_count_a_consumer_that_is_behind() {
            let (feed, mut body) = open(40);
            let sender = feed.sender.lock().unwrap().take().unwrap();
            assert_eq!(sender.push(Bytes::from(vec![1; 300 * 1024])), Pushed::Full);
            assert!(
                sender.stopped(),
                "nothing drained yet: a Resume will follow"
            );
            // The consumer is away for three idle periods; the exchange is paused meanwhile.
            thread::sleep(Duration::from_millis(120));
            let mut total = 0;
            while total < 300 * 1024 {
                total += next(&mut body).unwrap().unwrap().len();
            }
            assert_eq!(total, 300 * 1024);
            assert_eq!(*feed.events.lock().unwrap(), [Event::Resume]);
            sender.end();
            assert!(next(&mut body).is_none());
        }

        #[test]
        fn steady_chunks_keep_it_from_firing() {
            let (feed, mut body) = open(200);
            let sender = feed.sender.lock().unwrap().take().unwrap();
            let producer = thread::spawn(move || {
                for _ in 0..15 {
                    thread::sleep(Duration::from_millis(20));
                    sender.push(&b"x"[..]);
                }
                sender.end();
            });
            let mut total = 0;
            while let Some(chunk) = next(&mut body) {
                total += chunk.unwrap().len();
            }
            producer.join().unwrap();
            assert_eq!(total, 15);
        }
    }
}
