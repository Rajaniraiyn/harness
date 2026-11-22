//! The policy layer over one [`Transport`].

use std::{fmt, future::Future, sync::Arc};

use crate::{Config, Error, Request, Response, Transport, ws};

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
    /// # Errors
    ///
    /// The OS stack is unavailable, for example a missing libcurl.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Phase 0 stub; its unit consumes the arguments"
    )]
    pub fn new(config: Config) -> Result<Self, Error> {
        todo!("U5/U6/U7/U8/U9a: the OS transport")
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
    /// Dropping the future cancels the request.
    ///
    /// # Errors
    ///
    /// The transport's errors, plus (once the policy layer lands) invalid requests, head
    /// timeouts, too many redirects, and declared-length or size-limit violations.
    pub fn send(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<Response, Error>> + Send + 'static + use<> {
        // U4: the core adds validation (absolute http(s) URL, no engine-owned headers, known
        // body length), the head timeout (`rt::sleep_until`), the redirect loop of SPEC §4.1
        // (301/302/303 rewrite to GET, 307/308 only if replayable, `Config::redirects`),
        // the idle-guarded body, the declared-length check, `Config::max_body` and
        // credential stripping on cross-origin hops.
        let transport = Arc::clone(&self.transport);
        async move { transport.send(request).await }
    }

    /// Opens a WebSocket with `request`, an upgrade request with `GET`.
    ///
    /// # Errors
    ///
    /// The transport's errors; `Unsupported` when the transport has no WebSocket.
    pub fn websocket(
        &self,
        request: Request,
    ) -> impl Future<Output = Result<ws::WebSocket, Error>> + Send + 'static + use<> {
        // U4: the same validation and head timeout as `send`; no redirects.
        let transport = Arc::clone(&self.transport);
        async move { transport.websocket(request).await }
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("config", &self.config)
            .finish_non_exhaustive()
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
}
