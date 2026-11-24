//! Android: HttpEngine for apps, libcurl for Termux.
//!
//! An app registers a [`Host`] (the `JavaVM`, an `android.content.Context` and a
//! `java.util.concurrent.Executor`) once with [`register`]; [`Client::new`](crate::Client::new)
//! then uses `android.net.http.HttpEngine` (API 34, or API 31 to 33 with the S Extensions 7
//! mainline update): native HTTP/2, HTTP/3 and Brotli, system proxy and trust. Without a
//! host, `Client::new` uses the `dlopen`ed libcurl (Termux's `libcurl.so`, the Linux stack
//! under rt's epoll driver), and is [`Kind::Unsupported`] when none loads.
//!
//! The library owns no Android thread. HttpEngine's `UrlRequest.Callback` upcalls run on the
//! app's `Executor`, each storing into the response exchange and returning; dropping a
//! response or its body calls `UrlRequest.cancel()` on the dropping thread, and a consumer
//! that drained a full queue calls `UrlRequest.read` the same way. A dropped [`Host`] that was
//! never registered shuts its engine down on the app's executor.
//!
//! Policy is the client's: the engine's own redirect following is declined (`onRedirectReceived`
//! hands over the 3xx and cancels), it applies no timeouts of its own, and cookies are off.
//! The engine owns content coding (`Accept-Encoding` is not sent from the request) and
//! decodes what it knows. A request body is read whole before the request starts, since the
//! engine pulls an upload from its own executor and must not wait for a stream. WebSocket is
//! [`Kind::Unsupported`] (HttpEngine has none), and so is a proxy other than the system's.

mod shim;

use std::{
    fmt,
    sync::{Arc, OnceLock},
};

use jni::{
    JavaVM,
    objects::{Global, JObject},
};

use crate::{
    BoxFuture, Config, Error, Headers, Kind, Method, Proxy, Request, Response, Transport, Url,
    curl, exchange,
    httpengine::{self, Session},
};

/// App-provided JNI context: the VM, an `android.content.Context` and a
/// `java.util.concurrent.Executor`.
///
/// Holds process-lifetime global references; build it once and [`register`] it.
pub struct Host {
    vm: JavaVM,
    engine: Global<JObject<'static>>,
    executor: Global<JObject<'static>>,
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host").finish_non_exhaustive()
    }
}

impl Host {
    /// Captures the VM, builds the process's `HttpEngine` from `context` and promotes
    /// `executor` to a global reference. The context is not kept: the engine holds the
    /// application context it needs.
    ///
    /// # Safety
    ///
    /// `vm` is the process's `JavaVM`; `context` and `executor` are valid JNI references on
    /// the calling thread.
    ///
    /// # Errors
    ///
    /// [`Kind::Invalid`] for a null argument, [`Kind::Unsupported`] when HttpEngine is
    /// unavailable (API below 34 without the S Extensions 7 update, or the class is
    /// missing).
    pub unsafe fn from_raw(
        vm: *mut jni::sys::JavaVM,
        context: jni::sys::jobject,
        executor: jni::sys::jobject,
    ) -> Result<Self, Error> {
        if vm.is_null() || context.is_null() || executor.is_null() {
            return Err(Error::new(Kind::Invalid, "null JNI argument"));
        }
        // SAFETY: the caller's contract: the process's `JavaVM`.
        let vm = unsafe { JavaVM::from_raw(vm) };
        let (engine, executor) = vm
            .attach_current_thread(|env| {
                // SAFETY: the caller's contract: a valid reference on this thread, used for
                // this call only.
                let context = unsafe { JObject::from_raw(env, context) };
                // SAFETY: as above.
                let executor = unsafe { JObject::from_raw(env, executor) };
                shim::load(env, &context)?;
                let engine = shim::engine(env, &context)?;
                Ok::<_, jni::errors::Error>((engine, env.new_global_ref(&executor)?))
            })
            .map_err(|_| Error::new(Kind::Unsupported, "HttpEngine"))?;
        Ok(Self {
            vm,
            engine,
            executor,
        })
    }
}

impl Drop for Host {
    /// Shuts the engine down on the app's executor (`HttpEngine.shutdown` blocks, and must
    /// not run on the engine's own thread).
    fn drop(&mut self) {
        let _ = self
            .vm
            .attach_current_thread(|env| shim::shutdown(env, &self.engine, &self.executor));
    }
}

static HOST: OnceLock<Host> = OnceLock::new();

/// Installs the host once per process; `Client::new` then uses HttpEngine.
///
/// # Errors
///
/// [`Kind::Invalid`] on a second call.
pub fn register(host: Host) -> Result<(), Error> {
    HOST.set(host)
        .map_err(|_| Error::new(Kind::Invalid, "host already registered"))
}

/// The stack for `config`: HttpEngine when a host is registered, else libcurl.
///
/// # Errors
///
/// `Unsupported` when no libcurl qualifies, or `config` asks HttpEngine for a proxy it does
/// not offer.
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    let Some(host) = HOST.get() else {
        return Ok(Arc::new(curl::transport(config)?));
    };
    // HttpEngine follows the system's proxy settings and has no API for another.
    if !matches!(config.proxy, Proxy::System) {
        return Err(Error::new(Kind::Unsupported, "proxy"));
    }
    Ok(Arc::new(HttpEngine {
        host,
        user_agent: config.user_agent.to_string(),
        priority: httpengine::priority(config.qos),
        tag: config.traffic_tag.map(|tag| tag as i32),
    }))
}

/// The HttpEngine transport of the registered host.
#[derive(Clone)]
struct HttpEngine {
    host: &'static Host,
    user_agent: String,
    priority: i32,
    tag: Option<i32>,
}

impl HttpEngine {
    /// Starts one request. Everything it does is synchronous: the response cannot be
    /// observed before this returns.
    fn start(
        &self,
        method: Method,
        url: &Url,
        headers: &Headers,
        body: Option<&[u8]>,
    ) -> Result<exchange::Pending, Error> {
        let host = self.host;
        let callback = Arc::new(OnceLock::<Global<JObject<'static>>>::new());
        let control = Arc::clone(&callback);
        let (sender, pending) = exchange::channel(method, move |event| {
            if let Some(callback) = control.get() {
                shim::control(host, callback, event);
            }
        });
        let session = Arc::new(Session::new(url.clone(), sender));
        // The engine owns content coding, and refuses a request that names it.
        let mut fields: Vec<_> = headers
            .iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case("accept-encoding"))
            .collect();
        if headers.get("user-agent").is_none() {
            fields.push(("User-Agent", self.user_agent.as_str()));
        }
        let call = shim::Call {
            method: method.as_str(),
            url: url.as_str(),
            headers: fields,
            body,
            priority: self.priority,
            tag: self.tag,
        };
        let handle = host
            .vm
            .attach_current_thread(|env| shim::start(env, host, &session, &call))
            .map_err(|_| Error::new(Kind::Io, "HttpEngine"))?;
        // Before this returns nothing can resume or cancel the request.
        let _ = callback.set(handle);
        Ok(pending)
    }
}

impl Transport for HttpEngine {
    fn send(&self, request: Request) -> BoxFuture<'static, Result<Response, Error>> {
        let this = self.clone();
        Box::pin(async move {
            let Request {
                method,
                url,
                headers,
                body,
                ..
            } = request;
            let body = httpengine::upload(body).await?;
            this.start(method, &url, &headers, body.as_deref())?.await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_host_the_stack_is_curl_or_refused_by_name() {
        match transport(&Config::default()) {
            Ok(_) => {}
            Err(error) => assert_eq!(error.kind, Kind::Unsupported, "{error}"),
        }
    }

    #[test]
    fn a_null_argument_is_invalid() {
        // SAFETY: nothing is dereferenced: the arguments are refused first.
        let error = unsafe {
            Host::from_raw(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
        .unwrap_err();
        assert_eq!(error.kind, Kind::Invalid);
    }
}
