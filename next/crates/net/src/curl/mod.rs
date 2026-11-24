//! libcurl (Linux): the multi socket API on rt waits and one rt timer under the epoll driver.
//!
//! libcurl is loaded with `dlopen` (`sym`), so there is no link-time dependency; `gate` holds
//! the version and build decisions. [`multi`] is the engine that drives curl's multi handle
//! from the epoll set (no thread, no `curl_multi_poll` loop), `transfer` is one request,
//! `ws` is a WebSocket over `curl_ws_*`. The client owns every deadline and redirect: curl
//! is set up with neither.

#[cfg(target_os = "android")]
mod dl;
mod gate;
mod multi;
mod sym;
mod transfer;
mod ws;

use std::{
    ffi::{CString, c_int},
    sync::{Arc, Mutex},
};

use rt::Qos;

use crate::{
    BoxFuture, Code, Config, Error, Kind, Phase, Proxy, Request, Response, Transport, exchange,
};
use multi::{Engine, lock};
use sym::Api;

/// The libcurl transport. Its engine (the multi handle and its two timers) is created by
/// the first request, which runs where the epoll set is driven.
pub(crate) struct Curl {
    api: &'static Api,
    settings: Settings,
    qos: Qos,
    engine: Mutex<Option<Arc<Engine>>>,
}

/// Where a transfer's connections go.
pub(super) enum Route {
    /// The proxy environment decides (curl's own).
    Environment,
    /// Direct, whatever the environment says.
    Direct,
    /// This proxy.
    Via(CString),
}

/// The parts of [`Config`] a transfer's easy handle applies.
pub(super) struct Settings {
    user_agent: CString,
    proxy: Route,
    #[cfg(any(test, net_test_tls))]
    insecure_tls: bool,
}

/// The stack for `config`: loads libcurl, opens nothing yet.
///
/// # Errors
///
/// `Unsupported` when no libcurl qualifies (missing, too old, or with synchronous name
/// resolution), or it cannot reach an `https` proxy.
pub(crate) fn transport(config: &Config) -> Result<Curl, Error> {
    let api = sym::api()?;
    let c_string = |s: &str, ctx| CString::new(s).map_err(|_| Error::new(Kind::Invalid, ctx));
    let proxy = match &config.proxy {
        Proxy::System => Route::Environment,
        Proxy::None => Route::Direct,
        Proxy::Url(url) => {
            if url.scheme_is_https() && api.features & gate::CURL_VERSION_HTTPS_PROXY == 0 {
                // Never silently plaintext.
                return Err(Error::new(Kind::Unsupported, "https proxy"));
            }
            Route::Via(c_string(url.as_str(), "proxy")?)
        }
    };
    Ok(Curl {
        api,
        settings: Settings {
            user_agent: c_string(&config.user_agent, "user agent")?,
            proxy,
            #[cfg(any(test, net_test_tls))]
            insecure_tls: config.insecure_tls,
        },
        qos: config.qos,
        engine: Mutex::new(None),
    })
}

impl Curl {
    /// The engine, created on first use.
    fn engine(&self) -> Result<Arc<Engine>, Error> {
        let mut slot = lock(&self.engine);
        if let Some(engine) = &*slot {
            return Ok(Arc::clone(engine));
        }
        let engine = Engine::new(self.api, self.qos)?;
        *slot = Some(Arc::clone(&engine));
        Ok(engine)
    }

    /// Starts `request` on the engine: its easy handle is built here, on the caller's
    /// thread, and joins the multi at the next dispatch.
    fn start(&self, request: Request) -> Result<exchange::Pending, Error> {
        let engine = self.engine()?;
        let id = engine.next_id();
        let (sender, pending) =
            exchange::channel(request.method, transfer::control(Arc::clone(&engine), id));
        let transfer = transfer::Transfer::build(
            self.api,
            &self.settings,
            Arc::downgrade(&engine.hub),
            id,
            request,
            sender,
        )?;
        engine.submit(multi::Cmd::Start(transfer));
        Ok(pending)
    }
}

impl Transport for Curl {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        match self.start(request) {
            Ok(pending) => Box::pin(pending),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }

    fn websocket(
        &self,
        request: Request,
    ) -> BoxFuture<'static, Result<crate::ws::WebSocket, Error>> {
        match self
            .engine()
            .and_then(|engine| ws::open(&engine, &self.settings, request))
        {
            Ok(connect) => Box::pin(connect),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }
}

/// How far a transfer got when a curl call failed, which decides what a lost connection
/// and a timeout mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reached {
    /// No response head was delivered.
    Nothing,
    /// The head was delivered: the body is streaming.
    Head,
}

/// The [`Error`] of a failed curl call.
pub(super) fn error(code: c_int, reached: Reached) -> Error {
    let body = reached == Reached::Head;
    let (kind, ctx) = match code {
        5 | 6 => (Kind::Dns, "resolve"),
        7 => (Kind::Connect, "connect"),
        28 => (
            Kind::Timeout(if body { Phase::Idle } else { Phase::Head }),
            "curl",
        ),
        35 | 51 | 53 | 54 | 58 | 59 | 60 | 64 | 66 | 77 | 80 | 82 | 83 | 90 | 91 | 98 => {
            (Kind::Tls, "tls")
        }
        23 | 42 => (Kind::Cancelled, "aborted"),
        1 | 3 => (Kind::Invalid, "url"),
        47 => (Kind::TooManyRedirects, "redirects"),
        8 | 18 | 33 | 61 => (Kind::Protocol, "response"),
        // A connection that dies after the head is a body that ends short.
        52 | 55 | 56 if body => (Kind::Protocol, "connection lost"),
        _ => (Kind::Io, "curl"),
    };
    Error::new(kind, ctx).with_code(Code::Curl(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classes() {
        let kind = |code, reached| error(code, reached).kind;
        assert_eq!(kind(6, Reached::Nothing), Kind::Dns);
        assert_eq!(kind(7, Reached::Nothing), Kind::Connect);
        assert_eq!(kind(60, Reached::Nothing), Kind::Tls);
        assert_eq!(kind(42, Reached::Head), Kind::Cancelled);
        assert_eq!(kind(18, Reached::Head), Kind::Protocol);
        assert_eq!(kind(56, Reached::Head), Kind::Protocol, "a body cut short");
        assert_eq!(kind(56, Reached::Nothing), Kind::Io, "no response at all");
        assert_eq!(kind(28, Reached::Nothing), Kind::Timeout(Phase::Head));
        assert_eq!(kind(28, Reached::Head), Kind::Timeout(Phase::Idle));
        assert_eq!(error(7, Reached::Nothing).code, Code::Curl(7));
    }

    #[test]
    fn this_machines_libcurl_qualifies_or_is_refused_by_name() {
        match transport(&Config::default()) {
            Ok(_) => {}
            Err(error) => assert_eq!(error.kind, Kind::Unsupported, "{error}"),
        }
    }
}
