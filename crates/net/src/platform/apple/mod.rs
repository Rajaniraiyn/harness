//! The `NSURLSession` backend (macOS, iOS and the other Apple targets).
//!
//! One session per client, created on the first request, with a serial
//! delegate queue so each task's `didReceiveData:` calls arrive in order.
//! The request is built and the task resumed synchronously in
//! [`Transport::start`] (no Objective-C value crosses an `.await`); the
//! [`delegate`] answers through the exchange's [`ChunkSender`] from the
//! queue. Dropping the last client calls `finishTasksAndInvalidate`: bodies
//! and `WebSockets` still open keep their tasks, whose own drops cancel them.
//!
//! `CFNetwork` has no public switch to disable HTTP/2, so
//! [`HttpVersionPref::Http1`] fails [`Session::open`]; HTTP/3 comes from
//! `CFNetwork`'s own Alt-Svc discovery (or `assumesHTTP3Capable` under
//! `Http3`), so the core learns nothing here.

mod bridge;
mod delegate;
mod map;
#[cfg(feature = "ws")]
mod ws;

use std::sync::{Arc, Mutex, OnceLock};

use crate::http::Method;
use bytes::Bytes;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, Message};
use objc2_foundation::{
    NSArray, NSDictionary, NSMutableDictionary, NSMutableURLRequest, NSNumber, NSOperationQueue,
    NSQualityOfService, NSString, NSURLRequestCachePolicy, NSURLRequestNetworkServiceType,
    NSURLSession, NSURLSessionConfiguration, ns_string,
};

use self::bridge::{nsdata_from_bytes, nsstring, nsurl};
use self::delegate::{Hop, PendingHttp, SessionDelegate, TaskControl, sensitive_names};
use self::map::ServiceType;
#[cfg(feature = "ws")]
use self::ws::WebSocket;
use crate::error::NetError;
use crate::exchange::{BodyControl, ChunkSender};
use crate::options::{ClientOptions, HttpVersionPref};
use crate::policy::ProxyOptions;
#[cfg(feature = "ws")]
use crate::transport::{BoxFuture, WsTransport};
use crate::transport::{Prepared, Transport};
#[cfg(feature = "ws")]
use crate::util::oneshot;

/// "No limit" for an unset timeout: replaces `NSURLSession`'s 60 s idle and
/// 7-day resource defaults, so a quiet SSE stream behaves as on `WinHTTP` and
/// curl (the core enforces `total` itself).
const UNLIMITED: f64 = u32::MAX as f64;

/// The `NSURLSession` transport of one client.
pub(crate) struct Session {
    /// The client's options.
    options: Arc<ClientOptions>,
    /// Session and delegate, created on the first request.
    inner: OnceLock<Inner>,
}

/// A live session and its delegate.
struct Inner {
    /// The session (retains the delegate until invalidated).
    session: Retained<NSURLSession>,
    /// The delegate, for its task tables.
    delegate: Retained<SessionDelegate>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Otherwise session and delegate live until exit.
        self.session.finishTasksAndInvalidate();
    }
}

// SAFETY: `NSURLSession`, its delegate (mutex-guarded ivars) and the
// operation queue are thread-safe; `inner` is written once.
unsafe impl Send for Session {}
// SAFETY: as above.
unsafe impl Sync for Session {}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("open", &self.inner.get().is_some())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Check `options` against what `NSURLSession` can do (no session yet).
    ///
    /// # Errors
    /// [`NetError::Unsupported`] for HTTP/1-only or an `https://` proxy
    /// (the connection dictionary's `HTTPSProxy` speaks plaintext CONNECT).
    pub(crate) fn open(options: &Arc<ClientOptions>) -> Result<Self, NetError> {
        if options.http_version == HttpVersionPref::Http1 {
            return Err(NetError::Unsupported(
                "HttpVersionPref::Http1: NSURLSession cannot disable HTTP/2",
            ));
        }
        if options.proxy.wants_tls_proxy() {
            return Err(NetError::Unsupported("https:// proxies on NSURLSession"));
        }
        Ok(Self {
            options: Arc::clone(options),
            inner: OnceLock::new(),
        })
    }

    /// The session, created on first use.
    fn inner(&self) -> Result<&Inner, NetError> {
        foundation::ensure_loaded()?;
        Ok(self
            .inner
            .get_or_init(|| autoreleasepool(|_| open_session(&self.options))))
    }

    /// Build the task, register it and resume it (one autorelease pool).
    fn start_http(&self, mut req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let inner = self.inner()?;
        autoreleasepool(|_| {
            let body = req.body.take();
            let ns_req = self.url_request(&req, body)?;
            let task = inner.session.dataTaskWithRequest(&ns_req);
            let control = Arc::new(TaskControl {
                task,
                paused: Mutex::new(false),
            });
            tx.set_control(Arc::clone(&control) as Arc<dyn BodyControl>);
            let pending = Arc::new(PendingHttp {
                tx,
                redirects: req.redirects,
                sensitive: sensitive_names(&req.headers),
                hop: Mutex::new(Hop {
                    count: 0,
                    method: req.method,
                    url: req.url,
                }),
            });
            inner
                .delegate
                .ivars()
                .pending()
                .insert(control.task.taskIdentifier(), pending);
            control.task.resume();
            Ok(())
        })
    }

    /// Sync half of [`Transport::connect_ws`]: the resumed task and its
    /// handshake result.
    #[cfg(feature = "ws")]
    fn start_ws(&self, req: &Prepared) -> Result<(WebSocket, oneshot::Receiver<()>), NetError> {
        let inner = self.inner()?;
        autoreleasepool(|_| {
            let ns_req = self.url_request(req, None)?;
            let task = inner.session.webSocketTaskWithRequest(&ns_req);
            // The core's cap (NSURLSession's default is 1 MiB).
            task.setMaximumMessageSize(isize::try_from(req.max_ws_message).unwrap_or(isize::MAX));
            let (tx, rx) = oneshot::channel();
            inner
                .delegate
                .ivars()
                .opening()
                .insert(task.taskIdentifier(), tx);
            task.resume();
            Ok((WebSocket::new(task), rx))
        })
    }

    /// `req` as an `NSMutableURLRequest`.
    fn url_request(
        &self,
        req: &Prepared,
        body: Option<Bytes>,
    ) -> Result<Retained<NSMutableURLRequest>, NetError> {
        let url = nsurl(req.url.as_str())
            .ok_or_else(|| NetError::Invalid(format!("invalid url: {:?}", req.url)))?;
        let ns_req = NSMutableURLRequest::requestWithURL(&url);
        if req.method != Method::GET {
            ns_req.setHTTPMethod(&method_string(&req.method));
        }
        if !req.use_cookies {
            ns_req.setHTTPShouldHandleCookies(false);
        }
        match map::service_type(self.options.network_qos) {
            ServiceType::Default => {}
            ServiceType::Background => ns_req.setNetworkServiceType(
                NSURLRequestNetworkServiceType::NetworkServiceTypeBackground,
            ),
            ServiceType::ResponsiveData => ns_req.setNetworkServiceType(
                NSURLRequestNetworkServiceType::NetworkServiceTypeResponsiveData,
            ),
        }
        if req.h3 {
            ns_req.setAssumesHTTP3Capable(true);
        }
        ns_req.setTimeoutInterval(req.timeouts.idle.map_or(UNLIMITED, |d| d.as_secs_f64()));
        map::for_each_field(&req.headers, |name, value| {
            ns_req.setValue_forHTTPHeaderField(Some(&nsstring(value)), &nsstring(name));
        })?;
        // `NoCopy` `NSData` over the body (NSURLSession copies on resume).
        if let Some(body) = body {
            ns_req.setHTTPBody(Some(&nsdata_from_bytes(body)));
        }
        Ok(ns_req)
    }
}

impl Transport for Session {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        self.start_http(req, tx)
    }

    /// Resolves on `didOpenWithProtocol:`; dropping the future drops the
    /// socket, whose `Drop` cancels the handshake.
    #[cfg(feature = "ws")]
    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        let started = self.start_ws(&req);
        Box::pin(async move {
            let (socket, opened) = started?;
            opened.await?;
            Ok(Box::new(socket) as Box<dyn WsTransport>)
        })
    }
}

/// The method as an `NSString` (static for the common ones).
fn method_string(method: &Method) -> Retained<NSString> {
    let s: &'static NSString = match method.as_str() {
        "GET" => ns_string!("GET"),
        "POST" => ns_string!("POST"),
        "PUT" => ns_string!("PUT"),
        "DELETE" => ns_string!("DELETE"),
        "HEAD" => ns_string!("HEAD"),
        "PATCH" => ns_string!("PATCH"),
        "OPTIONS" => ns_string!("OPTIONS"),
        _ => return nsstring(method.as_str()),
    };
    s.retain()
}

/// A configured session over a fresh delegate and serial queue.
fn open_session(options: &ClientOptions) -> Inner {
    let config = if options.url_cache {
        NSURLSessionConfiguration::defaultSessionConfiguration()
    } else {
        let c = NSURLSessionConfiguration::ephemeralSessionConfiguration();
        c.setURLCache(None);
        c.setRequestCachePolicy(NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData);
        c
    };
    config.setHTTPShouldSetCookies(options.use_cookies);
    if let Some(n) = options.max_connections_per_host {
        config.setHTTPMaximumConnectionsPerHost(isize::try_from(n.get()).unwrap_or(isize::MAX));
    }
    config.setWaitsForConnectivity(options.waits_for_connectivity);
    // No `discretionary`: Apple ignores it outside background sessions, so
    // `Qos::Background` is the service type plus the queue's QoS.
    config.setAllowsCellularAccess(options.allows_cellular);
    let access = options.network_access();
    config.setAllowsExpensiveNetworkAccess(access.expensive);
    config.setAllowsConstrainedNetworkAccess(access.constrained);
    config
        .setTimeoutIntervalForRequest(options.timeouts.idle.map_or(UNLIMITED, |d| d.as_secs_f64()));
    config.setTimeoutIntervalForResource(UNLIMITED);
    apply_proxy(&config, &options.proxy);

    let queue = NSOperationQueue::new();
    // Serial: in-order `didReceiveData:` per task.
    queue.setMaxConcurrentOperationCount(1);
    queue.setName(Some(ns_string!("net.nsurlsession")));
    queue.setQualityOfService(NSQualityOfService(
        options.network_qos.to_ns_quality_of_service(),
    ));

    let delegate = SessionDelegate::new(options.accept_invalid_certs);
    // SAFETY: a valid configuration, delegate and queue; the session
    // retains all three.
    let session = unsafe {
        NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &config,
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        )
    };
    Inner { session, delegate }
}

/// The connection proxy dictionary: `System` leaves the system settings,
/// `None` installs an empty dictionary (no proxy), `Custom` the
/// `HTTP*` / `HTTPS*` / `ExceptionsList` keys.
fn apply_proxy(config: &NSURLSessionConfiguration, proxy: &ProxyOptions) {
    let custom = match proxy {
        ProxyOptions::System => return,
        ProxyOptions::None => None,
        ProxyOptions::Custom(c) => Some(c),
    };
    let dict = NSMutableDictionary::<NSString, AnyObject>::new();
    if let Some(c) = custom {
        let entries = [
            (
                c.http.as_ref(),
                ns_string!("HTTPEnable"),
                ns_string!("HTTPProxy"),
                ns_string!("HTTPPort"),
            ),
            (
                c.https.as_ref(),
                ns_string!("HTTPSEnable"),
                ns_string!("HTTPSProxy"),
                ns_string!("HTTPSPort"),
            ),
        ];
        for (url, enable, host, port) in entries {
            if let Some(url) = url {
                dict.insert(enable, &NSNumber::numberWithBool(true));
                dict.insert(host, &*nsstring(url.host()));
                dict.insert(port, &NSNumber::numberWithInt(i32::from(url.port())));
            }
        }
        if !c.bypass.is_empty() {
            let parts: Vec<Retained<NSString>> = c.bypass.iter().map(|b| nsstring(b)).collect();
            dict.insert(
                ns_string!("ExceptionsList"),
                &*NSArray::from_retained_slice(&parts),
            );
        }
    }
    let typed: &NSDictionary<NSString, AnyObject> = &dict;
    // SAFETY: `NSString` keys are objects, so the untyped view is valid.
    let untyped: &NSDictionary = unsafe { typed.cast_unchecked() };
    // SAFETY: the keys and values follow CFNetwork's proxy dictionary
    // schema (`kCFNetworkProxies*`).
    unsafe { config.setConnectionProxyDictionary(Some(untyped)) };
}

/// Lazy `Foundation.framework` mapping on macOS: an idle CLI linked with
/// `-dead_strip_dylibs` does not map Foundation, CoreFoundation and the
/// Swift runtime until its first request.
#[cfg(target_os = "macos")]
mod foundation {
    use std::sync::OnceLock;

    use crate::error::NetError;

    /// Where Foundation lives on every macOS.
    const PATH: &str = "/System/Library/Frameworks/Foundation.framework/Foundation";

    /// Map Foundation once (kept mapped for the life of the process).
    pub(super) fn ensure_loaded() -> Result<(), NetError> {
        static LOADED: OnceLock<Result<libloading::Library, String>> = OnceLock::new();
        let loaded = LOADED.get_or_init(|| {
            // SAFETY: Foundation's initialisers are safe to run on any
            // thread at any time; the handle is never closed.
            unsafe { libloading::Library::new(PATH) }.map_err(|e| e.to_string())
        });
        match loaded {
            Ok(_) => Ok(()),
            Err(e) => Err(NetError::io(format!(
                "net: cannot load Foundation.framework: {e}"
            ))),
        }
    }
}

/// Foundation is always linked on the other Apple targets.
#[cfg(not(target_os = "macos"))]
mod foundation {
    use crate::error::NetError;

    /// Nothing to load.
    #[expect(clippy::unnecessary_wraps, reason = "same signature as on macOS")]
    pub(super) const fn ensure_loaded() -> Result<(), NetError> {
        Ok(())
    }
}
