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
mod h2;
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
    alternatives: Arc<Mutex<quic::Cache>>,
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
        alternatives: Arc::default(),
        quic_credential: OnceLock::new(),
    })))
}

fn os_error(kind: Kind, context: &'static str, error: &io::Error) -> Error {
    let code = error.raw_os_error().map_or(Code::None, Code::Os);
    Error::new(kind, context).with_code(code)
}

/// Build a Winsock client and a fixture-only waiter for a parked HTTP/3 session.
///
/// # Errors
///
/// Winsock initialization failed.
#[cfg(net_test_tls)]
pub fn h3_test_client(
    config: Config,
) -> Result<(crate::Client, impl Fn(crate::Url) -> BoxFuture<'static, ()>), Error> {
    let transport = transport(&config)?;
    let cache = Arc::clone(&transport.0.alternatives);
    Ok((
        crate::Client::with_transport(config, transport),
        move |url| -> BoxFuture<'static, ()> {
            let cache = Arc::clone(&cache);
            Box::pin(std::future::poll_fn(move |cx| {
                lock(&cache).poll_parked(&url, cx)
            }))
        },
    ))
}

impl Transport for Winsock {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let response = send(&state, request).await?;
            quic::Cache::observe(
                &state.alternatives,
                &response.url,
                &response.headers,
                std::time::Instant::now(),
            );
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
    let replica = request.body.replica();
    // A request that never reached its server's processing, or whose reused connection was
    // lost, goes again on a fresh one: once per cause (a lost connection, a refusal, a server
    // that wants HTTP/1.1), and only a method whose repeat is harmless (RFC 9110 §9.2.2).
    for attempt in 0..3 {
        let opened = if attempt == 0 {
            // HTTP/3 when the origin advertised it, raced against TCP.
            match route::race(
                state,
                &request.url,
                request.body.len(),
                &hops,
                proxy_header.as_deref(),
            )
            .await?
            {
                route::Raced::Tcp(opened) => opened,
                route::Raced::Quic(session, connection) => {
                    request.headers.remove("proxy-authorization");
                    match quic::try_request(session, request, connection).await? {
                        quic::Attempt::Response(response) => return Ok(response),
                        quic::Attempt::Fallback(retry) => {
                            request = retry;
                            let mode = route::Mode::Request;
                            route::open(state, &request.url, &hops, mode, None).await?
                        }
                    }
                }
            }
        } else {
            let mode = route::Mode::FreshRequest;
            route::open(state, &request.url, &hops, mode, proxy_header.as_deref()).await?
        };
        let attempt = match opened {
            route::Opened::H1(connected) => {
                send_h1(
                    state,
                    &mut request,
                    *connected,
                    proxy_header.as_deref(),
                    replica.as_ref().and_then(crate::Body::replica),
                )
                .await?
            }
            route::Opened::H2 { conn, key } => {
                request.headers.remove("proxy-authorization");
                match conn.request(&mut request).await {
                    Ok(response) => Attempt::Done(response),
                    Err(h2::Failed { error, retry: true }) => {
                        if conn.requires_h1() {
                            state.pool.h1_only(&key, &conn);
                        } else {
                            state.pool.forget(&key, &conn);
                        }
                        Attempt::Again(error, Resend::Unprocessed)
                    }
                    Err(h2::Failed { error, .. }) => return Err(error),
                }
            }
        };
        let (error, cause) = match attempt {
            Attempt::Done(response) => return Ok(response),
            Attempt::Again(error, cause) => (error, cause),
        };
        let Some(body) = replica
            .as_ref()
            .and_then(crate::Body::replica)
            .filter(|_| cause.allows(request.method))
        else {
            return Err(error);
        };
        request.body = body;
    }
    Err(Error::new(Kind::Protocol, "request resent too often"))
}

enum Attempt {
    Done(Response),
    /// The exchange failed: a fresh connection may take the request, as far as [`Resend`]
    /// allows.
    Again(Error, Resend),
}

/// Why a request may go again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resend {
    /// A reused connection was lost after the request committed: the server may have acted
    /// on it, so only a method whose repeat is harmless goes again (RFC 9110 §9.2.2).
    Lost,
    /// The server never processed it (never written, refused, above a GOAWAY's last stream:
    /// RFC 9113 §8.7): any method goes again.
    Unprocessed,
}

impl Resend {
    fn allows(self, method: crate::Method) -> bool {
        self == Self::Unprocessed || method.is_idempotent()
    }
}

async fn send_h1(
    state: &State,
    request: &mut Request,
    mut connected: route::Route,
    proxy_header: Option<&str>,
    replica: Option<crate::Body>,
) -> Result<Attempt, Error> {
    if !connected.wire.proxy_form || proxy_header.is_none() {
        request.headers.remove("proxy-authorization");
    }
    let mut saw = false;
    let response = conn::request(&mut connected.wire, request, &mut saw).await;
    // A reused connection may have been closed by the peer after it committed the request.
    if !saw
        && connected.reused
        && let Err(error) = &response
        && matches!(error.kind, Kind::Io | Kind::Protocol)
    {
        return Ok(Attempt::Again(*error, Resend::Lost));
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
        (head, upload) = conn::request(&mut connected.wire, request, &mut saw).await?;
    }
    let reusable = upload && !authenticated && proxy_header.is_none() && !manual_origin_auth;
    let reuse = reusable.then(|| (Arc::clone(&state.pool), connected.key));
    conn::deliver(connected.wire, request, head, reuse).map(Attempt::Done)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Method;

    #[test]
    fn what_may_be_sent_again() {
        for method in [Method::Get, Method::Put, Method::Delete] {
            assert!(Resend::Lost.allows(method) && Resend::Unprocessed.allows(method));
        }
        assert!(
            !Resend::Lost.allows(Method::Post),
            "it may have been acted on"
        );
        assert!(!Resend::Lost.allows(Method::Patch));
        assert!(Resend::Unprocessed.allows(Method::Post), "it never was");
        assert!(Resend::Unprocessed.allows(Method::Patch));
    }
}
