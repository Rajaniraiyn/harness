//! The crate's own HTTP/1.1 and WebSocket stack on Winsock and SChannel.

mod conn;
mod dial;
mod dns;
mod pool;
mod proxy;
mod quic;
mod route;
mod socket;
mod wslane;

mod auth;
mod h1;
mod hpack;
mod inflate;
mod tls;
mod ws;

use std::{
    io,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    task::{Context, Poll, Waker},
};

use atomic_waker::AtomicWaker;

use crate::{BoxFuture, Code, Config, Error, Kind, Request, Response, Transport};

struct State {
    config: Config,
    credential: OnceLock<Result<Arc<tls::Credential>, Error>>,
    pool: pool::Shared,
    system_proxy: proxy::System,
    alternatives: Mutex<quic::Cache>,
    quic_credential: OnceLock<Result<Arc<quic::Credential>, Error>>,
}

impl State {
    fn credential(&self) -> Result<&Arc<tls::Credential>, Error> {
        self.credential
            .get_or_init(|| tls::Credential::new(&self.config).map(Arc::new))
            .as_ref()
            .map_err(|error| *error)
    }
}

/// A Windows Thread Pool I/O transport.
pub(crate) struct Winsock(Arc<State>);

impl std::fmt::Debug for Winsock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Winsock").finish_non_exhaustive()
    }
}

/// Builds the Winsock stack without opening a connection.
///
/// # Errors
///
/// Winsock initialization failed.
pub(crate) fn transport(config: &Config) -> Result<Winsock, Error> {
    socket::startup().map_err(|e| os_error(Kind::Io, "Winsock startup", &e))?;

    Ok(Winsock(Arc::new(State {
        config: config.clone(),
        credential: OnceLock::new(),
        pool: Arc::default(),
        system_proxy: proxy::System::default(),
        alternatives: Mutex::default(),
        quic_credential: OnceLock::new(),
    })))
}

fn os_error(kind: Kind, context: &'static str, error: &io::Error) -> Error {
    let code = error.raw_os_error().map_or(Code::None, Code::Os);
    Error::new(kind, context).with_code(code)
}

impl Transport for Winsock {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let response = send(&state, request).await?;
            if matches!(
                response.version,
                crate::Version::Http1 | crate::Version::Http2
            ) {
                let old = lock(&state.alternatives).observe(
                    &response.url,
                    &response.headers,
                    std::time::Instant::now(),
                );
                drop(old);
            }
            Ok(response)
        })
    }

    fn websocket(
        &self,
        request: Request,
    ) -> BoxFuture<'static, Result<crate::ws::WebSocket, Error>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move { wslane::upgrade(&state, request).await })
    }
}

async fn send(state: &State, mut request: Request) -> Result<Response, Error> {
    defaults(state, &mut request)?;
    let hops = route::select(state, &request.url).await?;
    let proxy_header = proxy_header(state, &request.headers).map(str::to_owned);
    let mut connected = match route::race(
        state,
        &request.url,
        request.body.len(),
        &hops,
        proxy_header.as_deref(),
    )
    .await?
    {
        route::Raced::Tcp(connected) => connected,
        route::Raced::Quic(session) => {
            request.headers.remove("proxy-authorization");
            match quic::try_request(session, request).await? {
                quic::Attempt::Response(response) => return Ok(response),
                quic::Attempt::Unprocessed(retry) => {
                    request = retry;
                    route::open(state, &request.url, &hops, route::Mode::FreshRequest, None).await?
                }
            }
        }
    };
    if !connected.wire.proxy_form || proxy_header.is_none() {
        request.headers.remove("proxy-authorization");
    }
    let replica = request.body.replica();
    let mut saw = false;
    let mut response = conn::request(&mut connected.wire, &mut request, &mut saw).await;
    // A reused connection may have been closed by the peer after it committed the request: only
    // a method whose repeat is harmless (RFC 9110 Ã‚Â§9.2.2) is sent again on a fresh one.
    if !saw
        && connected.reused
        && request.method.is_idempotent()
        && let (Err(error), Some(body)) =
            (&response, replica.as_ref().and_then(crate::Body::replica))
        && matches!(error.kind, Kind::Io | Kind::Protocol)
    {
        drop(connected);
        request.body = body;
        connected = route::open(
            state,
            &request.url,
            &hops,
            route::Mode::FreshRequest,
            proxy_header.as_deref(),
        )
        .await?;
        if !connected.wire.proxy_form || proxy_header.is_none() {
            request.headers.remove("proxy-authorization");
        }
        response = conn::request(&mut connected.wire, &mut request, &mut saw).await;
    }
    let (mut head, mut upload) = response?;
    let origin = request.url.clone();
    let mut origin_auth = route::Auth::new(&origin, state.config.autologon);
    let mut proxy_auth = connected
        .proxy
        .as_ref()
        .map(|p| route::Auth::new(p, state.config.autologon));
    let manual_origin_auth = request.headers.get("authorization").is_some();
    let mut authenticated = false;
    while let Some(body) = replica.as_ref().and_then(crate::Body::replica)
        && upload
        && h1::keep_alive(&head)
        && !matches!(
            h1::framing(request.method, &head)?,
            h1::Framing::CloseDelimited
        )
    {
        let (auth, challenge, header) = match head.status.get() {
            401 if !manual_origin_auth => (&mut origin_auth, "www-authenticate", "authorization"),
            407 if connected.wire.proxy_form && proxy_header.is_none() => {
                let Some(auth) = &mut proxy_auth else { break };
                (auth, "proxy-authenticate", "proxy-authorization")
            }
            _ => break,
        };
        let Some(answer) = auth.answer(&head.headers, challenge)? else {
            break;
        };
        route::drain(&mut connected.wire, &head, request.method).await?;
        request.headers.insert_sensitive(header, &answer.value)?;
        // A leg that cannot authenticate (an NTLM NEGOTIATE message) goes without the body: it
        // travels once, with the leg that can succeed.
        request.body = if answer.authenticates {
            body
        } else {
            crate::Body::empty()
        };
        authenticated = true;
        (head, upload) = conn::request(&mut connected.wire, &mut request, &mut saw).await?;
    }
    let reusable = upload && !authenticated && proxy_header.is_none() && !manual_origin_auth;
    let reuse = reusable.then(|| (Arc::clone(&state.pool), connected.key));
    conn::deliver(connected.wire, &request, head, reuse)
}

fn defaults(state: &State, request: &mut Request) -> Result<(), Error> {
    if request.headers.get("user-agent").is_none() {
        request
            .headers
            .insert("user-agent", &state.config.user_agent)?;
    }
    if request.headers.get("accept-encoding").is_none() {
        request.headers.insert("accept-encoding", "gzip, deflate")?;
    }
    Ok(())
}

fn proxy_header<'a>(state: &State, headers: &'a crate::Headers) -> Option<&'a str> {
    if matches!(state.config.proxy, crate::Proxy::Url(_)) {
        headers.get("proxy-authorization")
    } else {
        None
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Signal<T> {
    result: Mutex<Option<T>>,
    waker: AtomicWaker,
}

impl<T> Default for Signal<T> {
    fn default() -> Self {
        Self {
            result: Mutex::new(None),
            waker: AtomicWaker::new(),
        }
    }
}

impl<T> Signal<T> {
    fn finish(&self, value: T) {
        *lock(&self.result) = Some(value);
        self.waker.wake();
    }

    fn ready(&self) -> bool {
        lock(&self.result).is_some()
    }

    fn watch(&self, waker: &Waker) {
        self.waker.register(waker);
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<T> {
        self.watch(cx.waker());
        match lock(&self.result).take() {
            Some(value) => Poll::Ready(value),
            None => Poll::Pending,
        }
    }

    async fn wait(&self) -> T {
        std::future::poll_fn(|cx| self.poll(cx)).await
    }
}
