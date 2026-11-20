//! `NSURLSession` backend.
//!
//! A serial delegate queue preserves per-task data callback order.
//! Callbacks that wake a task use `rt::os_callback` to contain panics
//! before returning to Foundation. `NSURLSessionTask` supports calling
//! `suspend`, `resume` and `cancel` from any thread.
//!
//! The last `Client` calls `finishTasksAndInvalidate`. The session keeps
//! the delegate until outstanding bodies and `WebSockets` finish. A
//! completed task releases the delegate's references back to the session.
//!
//! `CFNetwork` has no public HTTP/2 disable switch, so `Http1` fails client
//! creation with `Unsupported`. `CFNetwork` can still discover HTTP/3
//! through Alt-Svc under `Http2`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use block2::{Block, RcBlock, StackBlock};
use bytes::Bytes;
use http::{HeaderMap, Method, Uri};
use objc2::ClassType;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{
    NSData, NSDictionary, NSError, NSHTTPURLResponse, NSMutableDictionary, NSMutableURLRequest,
    NSNumber, NSObject, NSObjectProtocol, NSOperationQueue, NSQualityOfService, NSRange, NSString,
    NSURL, NSURLAuthenticationChallenge, NSURLCredential, NSURLRequest, NSURLRequestCachePolicy,
    NSURLRequestNetworkServiceType, NSURLResponse, NSURLSession,
    NSURLSessionAuthChallengeDisposition, NSURLSessionConfiguration, NSURLSessionDataDelegate,
    NSURLSessionDataTask, NSURLSessionDelegate, NSURLSessionResponseDisposition, NSURLSessionTask,
    NSURLSessionTaskDelegate, NSURLSessionTaskMetrics, NSURLSessionWebSocketCloseCode,
    NSURLSessionWebSocketDelegate, NSURLSessionWebSocketMessage, NSURLSessionWebSocketMessageType,
    NSURLSessionWebSocketTask, ns_string,
};

use super::Prepared;

/// An unset timeout means "no limit" on every backend: replaces NSURLSession's
/// 60 s idle and 7-day resource defaults so a quiet SSE stream behaves as on
/// WinHTTP and curl.
const UNLIMITED: f64 = u32::MAX as f64;
use crate::error::{NetError, TimeoutPhase};
use crate::options::{ClientOptions, HttpVersionPref};
use crate::policy::{self, ProxyOptions, Redirect, Redirects};
use crate::reactor::{BodyControl, COALESCE_MAX, ChunkSender, HeadInfo};
use crate::response::Head;
use crate::util::{oneshot, try_append_header_bytes};
use crate::ws::WsMessage;

/// Per-task state the delegate needs.
struct PendingHttp {
    tx: ChunkSender,
    redirects: Redirects,
    hop: Mutex<Hop>,
}

impl PendingHttp {
    /// The current hop's URL once a redirect was followed.
    fn redirected_url(&self) -> Option<Uri> {
        let hop = crate::util::lock(&self.hop);
        (hop.count > 0).then(|| hop.uri.clone())
    }
}

/// Current request of a redirect chain.
struct Hop {
    count: u32,
    method: Method,
    uri: Uri,
}

struct DelegateIvars {
    pending: Mutex<HashMap<usize, Arc<PendingHttp>>>,
    /// WebSocket tasks awaiting `didOpenWithProtocol` (or failure).
    opening: Mutex<HashMap<usize, oneshot::Sender<()>>>,
    accept_invalid_certs: bool,
}

impl DelegateIvars {
    fn pending(&self) -> MutexGuard<'_, HashMap<usize, Arc<PendingHttp>>> {
        crate::util::lock(&self.pending)
    }

    fn opening(&self) -> MutexGuard<'_, HashMap<usize, oneshot::Sender<()>>> {
        crate::util::lock(&self.opening)
    }

    fn get(&self, task: &NSURLSessionTask) -> Option<Arc<PendingHttp>> {
        self.pending().get(&task.taskIdentifier()).cloned()
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = DelegateIvars]
    #[name = "NetSessionDelegate"]
    struct SessionDelegate;

    unsafe impl NSObjectProtocol for SessionDelegate {}

    unsafe impl NSURLSessionDelegate for SessionDelegate {
        #[unsafe(method(URLSession:didReceiveChallenge:completionHandler:))]
        fn did_receive_challenge(
            &self,
            _session: &NSURLSession,
            challenge: &NSURLAuthenticationChallenge,
            completion_handler: &Block<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            autoreleasepool(|_| {
                let server_trust = ns_string!("NSURLAuthenticationMethodServerTrust");
                let space = challenge.protectionSpace();
                let is_server_trust = space
                    .authenticationMethod()
                    .isEqual(Some(server_trust as &AnyObject));
                if self.ivars().accept_invalid_certs && is_server_trust {
                    // credentialForTrust: / serverTrust are Security-gated in objc2;
                    // call via msg_send so we don't pull in the Security crate.
                    // SAFETY: `serverTrust` returns a SecTrustRef (+0) for server-trust challenges.
                    let trust: *mut AnyObject = unsafe { msg_send![&*space, serverTrust] };
                    // SAFETY: `credentialForTrust:` accepts that SecTrustRef; returns +0 credential.
                    let cred: *mut NSURLCredential =
                        unsafe { msg_send![NSURLCredential::class(), credentialForTrust: trust] };
                    completion_handler
                        .call((NSURLSessionAuthChallengeDisposition::UseCredential, cred));
                } else {
                    completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                        std::ptr::null_mut(),
                    ));
                }
            });
        }
    }

    unsafe impl NSURLSessionTaskDelegate for SessionDelegate {
        #[unsafe(method(URLSession:task:didCompleteWithError:))]
        fn task_completed(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            error: Option<&NSError>,
        ) {
            autoreleasepool(|_| {
                rt::os_callback(|| {
                    let id = task.taskIdentifier();
                    let pending = self.ivars().pending().remove(&id);
                    if let Some(pending) = pending {
                        match error {
                            Some(err) => pending.tx.fail(map_ns_error(err)),
                            None => pending.tx.close(),
                        }
                        return;
                    }
                    // A WebSocket task that ends before opening: rejected upgrade,
                    // transport failure or cancellation.
                    let opening = self.ivars().opening().remove(&id);
                    if let Some(opened) = opening {
                        opened.complete(Err(error.map_or_else(
                            || NetError::Protocol("websocket closed before the handshake".into()),
                            map_ns_error,
                        )));
                    }
                });
            });
        }

        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        fn will_redirect(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            response: &NSHTTPURLResponse,
            request: &NSURLRequest,
            completion_handler: &Block<dyn Fn(*mut NSURLRequest)>,
        ) {
            autoreleasepool(|_| {
                let mut next = None;
                rt::os_callback(|| {
                    next = self
                        .ivars()
                        .get(task)
                        .and_then(|p| redirect_request(&p, task, response, request));
                });
                let ptr = next.as_deref().map_or(std::ptr::null_mut(), |r| {
                    std::ptr::from_ref::<NSURLRequest>(r).cast_mut()
                });
                completion_handler.call((ptr,));
            });
        }

        /// Runs before `didCompleteWithError`, so the body is still open.
        #[unsafe(method(URLSession:task:didFinishCollectingMetrics:))]
        fn did_finish_metrics(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            metrics: &NSURLSessionTaskMetrics,
        ) {
            autoreleasepool(|pool| {
                rt::os_callback(|| {
                    let Some(pending) = self.ivars().get(task) else {
                        return;
                    };
                    let version = metrics
                        .transactionMetrics()
                        .lastObject()
                        .and_then(|t| t.networkProtocolName())
                        .and_then(|name| {
                            // SAFETY: `name` is an immutable `NSString` held across the pool.
                            super::alpn_version(unsafe { name.to_str(pool) })
                        });
                    if let Some(version) = version {
                        pending.tx.set_version(version);
                    }
                });
            });
        }
    }

    unsafe impl NSURLSessionWebSocketDelegate for SessionDelegate {
        #[unsafe(method(URLSession:webSocketTask:didOpenWithProtocol:))]
        fn ws_opened(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionWebSocketTask,
            _protocol: Option<&NSString>,
        ) {
            autoreleasepool(|_| {
                rt::os_callback(|| {
                    let opening = self.ivars().opening().remove(&task.taskIdentifier());
                    if let Some(opened) = opening {
                        opened.complete(Ok(()));
                    }
                });
            });
        }
    }

    unsafe impl NSURLSessionDataDelegate for SessionDelegate {
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        fn did_receive_response(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            response: &NSURLResponse,
            completion_handler: &Block<dyn Fn(NSURLSessionResponseDisposition)>,
        ) {
            autoreleasepool(|pool| {
                rt::os_callback(|| {
                    if let Some(pending) = self.ivars().get(task) {
                        match parse_response(response, pool) {
                            Ok(head) => pending.tx.respond_with(
                                head,
                                HeadInfo {
                                    url: pending.redirected_url(),
                                    // `CFNetwork` decodes gzip / deflate / br
                                    // regardless of `Accept-Encoding`.
                                    decoded: true,
                                },
                            ),
                            Err(e) => pending.tx.fail(e),
                        }
                    }
                });
                completion_handler.call((NSURLSessionResponseDisposition::Allow,));
            });
        }

        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn did_receive_data(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            data: &NSData,
        ) {
            autoreleasepool(|_| {
                rt::os_callback(|| {
                    let Some(pending) = self.ivars().get(task) else {
                        return;
                    };
                    if data.is_empty() {
                        return;
                    }
                    if data.len() < COALESCE_MAX {
                        // Enumerate byte ranges so discontiguous `_NSDispatchData`
                        // from CFNetwork never triggers `-[NSData bytes]` flattening.
                        let block = StackBlock::new(
                            |bytes: NonNull<c_void>,
                             range: NSRange,
                             _stop: NonNull<objc2::runtime::Bool>| {
                                if range.length > 0 {
                                    // SAFETY: Foundation passes a valid contiguous slice for `range.length`.
                                    let slice = unsafe {
                                        std::slice::from_raw_parts(
                                            bytes.as_ptr().cast::<u8>(),
                                            range.length,
                                        )
                                    };
                                    pending.tx.push(slice);
                                }
                            },
                        );
                        data.enumerateByteRangesUsingBlock(&block);
                    } else {
                        pending.tx.push(nsdata_to_bytes(data));
                    }
                });
            });
        }
    }
);

impl SessionDelegate {
    fn new(options: &ClientOptions) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            pending: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            accept_invalid_certs: options.accepts_invalid_certs(),
        });
        // SAFETY: NSObject's designated initialiser on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// Apply the core redirect policy to one hop; `None` = deliver the 3xx.
fn redirect_request(
    pending: &PendingHttp,
    task: &NSURLSessionTask,
    response: &NSHTTPURLResponse,
    request: &NSURLRequest,
) -> Option<Retained<NSURLRequest>> {
    let to: Uri = autoreleasepool(|pool| {
        let s = request.URL()?.absoluteString()?;
        // SAFETY: `s` is an immutable `NSString` held for this pool.
        unsafe { s.to_str(pool) }.parse().ok()
    })?;
    let mut hop = crate::util::lock(&pending.hop);
    let status = u16::try_from(response.statusCode()).unwrap_or(0);
    match policy::redirect(
        pending.redirects,
        hop.count,
        status,
        &hop.method,
        &hop.uri,
        &to,
    ) {
        Redirect::Stop => None,
        Redirect::TooMany => {
            pending.tx.fail(NetError::TooManyRedirects);
            task.cancel();
            None
        }
        Redirect::Follow {
            method,
            drop_body,
            strip_credentials,
        } => {
            let next = objc2_foundation::NSMutableCopying::mutableCopy(request);
            if let Some(m) = static_method(&method) {
                next.setHTTPMethod(m);
            } else {
                next.setHTTPMethod(&str_to_nsstring(method.as_str()));
            }
            if drop_body {
                next.setHTTPBody(None);
            }
            let body = policy::BODY_HEADERS.iter().filter(|_| drop_body);
            let credentials = policy::CREDENTIAL_HEADERS
                .iter()
                .filter(|_| strip_credentials);
            for name in body.chain(credentials) {
                clear_http_header(&next, name);
            }
            *hop = Hop {
                count: hop.count + 1,
                method,
                uri: to,
            };
            Some(Retained::into_super(next))
        }
    }
}

/// Session + delegate, created on first use.
struct AppleSession {
    session: Retained<NSURLSession>,
    delegate: Retained<SessionDelegate>,
}

impl Drop for AppleSession {
    fn drop(&mut self) {
        // Otherwise session + delegate leak until exit. Tasks still owned by
        // bodies / WebSockets run on; their own drop cancels them.
        self.session.finishTasksAndInvalidate();
    }
}

pub(crate) struct PlatformClient {
    options: Arc<ClientOptions>,
    session: OnceLock<AppleSession>,
}

// SAFETY: NSURLSession, its delegate (Mutex-guarded ivars) and the operation
// queue are thread-safe Foundation objects; the session is set once.
unsafe impl Send for PlatformClient {}
// SAFETY: as above.
unsafe impl Sync for PlatformClient {}

impl std::fmt::Debug for PlatformClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformClient").finish_non_exhaustive()
    }
}

impl PlatformClient {
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        if options.http_version == HttpVersionPref::Http1 {
            return Err(NetError::Unsupported(
                "HttpVersionPref::Http1: NSURLSession cannot disable HTTP/2",
            ));
        }
        // `HTTPSProxy` in the connection dictionary uses plaintext CONNECT.
        super::require_plaintext_proxy(&options.proxy, "https:// proxies on NSURLSession")?;
        Ok(Self {
            options,
            session: OnceLock::new(),
        })
    }

    fn session(&self) -> &AppleSession {
        self.session.get_or_init(|| open_session(&self.options))
    }

    /// Create + resume the data task synchronously: `ObjC` values are `!Send`
    /// and must not live across an `.await`.
    pub(crate) fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        autoreleasepool(|_| {
            let s = self.session();
            let (ns_req, redirects, hop) = self.url_request(req)?;
            let task = s.session.dataTaskWithRequest(&ns_req);
            tx.set_control(Arc::new(TaskControl {
                task: task.clone(),
                paused: Mutex::new(false),
            }));
            s.delegate.ivars().pending().insert(
                task.taskIdentifier(),
                Arc::new(PendingHttp {
                    tx,
                    redirects,
                    hop: Mutex::new(hop),
                }),
            );
            task.resume();
            Ok(())
        })
    }

    /// Resolves on `didOpenWithProtocol`; dropping the future drops the
    /// socket, whose `Drop` cancels the pending handshake.
    pub(crate) async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        let (socket, opened) = self.start_ws(req)?;
        opened.await?;
        Ok(socket)
    }

    /// Sync half of [`Self::connect_ws`]: no `ObjC` value across the `.await`.
    fn start_ws(
        &self,
        req: Prepared,
    ) -> Result<(PlatformWebSocket, oneshot::Receiver<()>), NetError> {
        autoreleasepool(|_| {
            let s = self.session();
            let max = isize::try_from(self.options.max_ws_message).unwrap_or(isize::MAX);
            let (ns_req, _, _) = self.url_request(req)?;
            let task = s.session.webSocketTaskWithRequest(&ns_req);
            // The core's message cap (NSURLSession's default is 1 MiB).
            task.setMaximumMessageSize(max);
            let (tx, rx) = oneshot::channel();
            s.delegate
                .ivars()
                .opening()
                .insert(task.taskIdentifier(), tx);
            task.resume();
            Ok((PlatformWebSocket { task }, rx))
        })
    }

    fn url_request(
        &self,
        req: Prepared,
    ) -> Result<(Retained<NSMutableURLRequest>, Redirects, Hop), NetError> {
        let Prepared {
            method,
            url,
            uri,
            headers,
            body,
            redirects,
            timeouts,
            use_cookies,
            h3,
        } = req;
        // `Bytes::from(String)` keeps the UTF-8 buffer; NoCopy `NSString` borrows it.
        let ns_url = NSURL::URLWithString(&bytes_to_nsstring(Bytes::from(url)))
            .ok_or_else(|| NetError::Invalid(format!("invalid url: {uri}")))?;
        let ns_req = NSMutableURLRequest::requestWithURL(&ns_url);
        if method != Method::GET {
            if let Some(m) = static_method(&method) {
                ns_req.setHTTPMethod(m);
            } else {
                ns_req.setHTTPMethod(&str_to_nsstring(method.as_str()));
            }
        }
        if !use_cookies {
            ns_req.setHTTPShouldHandleCookies(false);
        }
        let service = qos_to_network_service(self.options.network_qos);
        if service != NSURLRequestNetworkServiceType::NetworkServiceTypeDefault {
            ns_req.setNetworkServiceType(service);
        }
        // `h3` = `Http3`; everything else is left to CFNetwork's own
        // Alt-Svc discovery (core learns nothing on Apple).
        if h3 {
            ns_req.setAssumesHTTP3Capable(true);
        }
        ns_req.setTimeoutInterval(timeouts.idle.map_or(UNLIMITED, |d| d.as_secs_f64()));
        if !headers.is_empty() {
            // `setValue` replaces, so repeated fields are joined (RFC 9110 §5.3;
            // `Cookie` with `; `, RFC 6265 §5.4). An `NSString` needs UTF-8:
            // other bytes are rejected, never dropped.
            let mut joined = Vec::new();
            for name in headers.keys() {
                let mut values = headers.get_all(name).iter();
                let Some(first) = values.next() else {
                    continue;
                };
                let first_bytes = first.as_bytes();
                if std::str::from_utf8(first_bytes).is_err() {
                    return Err(NetError::Invalid(format!(
                        "header {name}: NSURLRequest needs UTF-8"
                    )));
                }
                let val = if let Some(second) = values.next() {
                    let sep: &[u8] = if name == http::header::COOKIE {
                        b"; "
                    } else {
                        b", "
                    };
                    joined.clear();
                    joined.extend_from_slice(first_bytes);
                    for value in std::iter::once(second).chain(values) {
                        let v = value.as_bytes();
                        if std::str::from_utf8(v).is_err() {
                            return Err(NetError::Invalid(format!(
                                "header {name}: NSURLRequest needs UTF-8"
                            )));
                        }
                        joined.extend_from_slice(sep);
                        joined.extend_from_slice(v);
                    }
                    bytes_to_nsstring(Bytes::from(std::mem::take(&mut joined)))
                } else {
                    bytes_to_nsstring(Bytes::copy_from_slice(first_bytes))
                };
                set_http_header(&ns_req, name, Some(&val));
            }
        }
        if let Some(body) = body {
            ns_req.setHTTPBody(Some(&bytes_to_nsdata(body)));
        }
        Ok((
            ns_req,
            redirects,
            Hop {
                count: 0,
                method,
                uri,
            },
        ))
    }
}

/// Load `Foundation.framework` lazily via `dlopen2` on first network session so
/// idle macOS CLI / REPL processes don't map Foundation + CoreFoundation + Swift
/// at startup when linked with `-Wl,-dead_strip_dylibs`.
#[cfg(target_os = "macos")]
fn ensure_foundation_loaded() {
    static LOADED: OnceLock<dlopen2::raw::Library> = OnceLock::new();
    LOADED.get_or_init(|| {
        dlopen2::raw::Library::open("/System/Library/Frameworks/Foundation.framework/Foundation")
            .expect("net: failed to load Foundation.framework")
    });
}

#[cfg(not(target_os = "macos"))]
fn ensure_foundation_loaded() {}

fn open_session(options: &ClientOptions) -> AppleSession {
    ensure_foundation_loaded();
    autoreleasepool(|_| open_session_inner(options))
}

fn open_session_inner(options: &ClientOptions) -> AppleSession {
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
    // No `discretionary`: Apple ignores it outside background-identifier
    // sessions, so `Qos::Background` is `networkServiceType` + queue QoS.
    #[cfg(target_os = "ios")]
    if options.multipath_handover {
        config
            .setMultipathServiceType(objc2_foundation::NSURLSessionMultipathServiceType::Handover);
    }
    config.setAllowsCellularAccess(options.allows_cellular);
    let access = options.network_access();
    config.setAllowsExpensiveNetworkAccess(access.expensive);
    config.setAllowsConstrainedNetworkAccess(access.constrained);
    // See [`UNLIMITED`]; the core enforces `total` itself.
    config
        .setTimeoutIntervalForRequest(options.timeouts.idle.map_or(UNLIMITED, |d| d.as_secs_f64()));
    config.setTimeoutIntervalForResource(UNLIMITED);
    apply_proxy(&config, &options.proxy);

    let queue = NSOperationQueue::new();
    // Serial: required for in-order didReceiveData per task.
    queue.setMaxConcurrentOperationCount(1);
    queue.setName(Some(ns_string!("net.nsurlsession")));
    queue.setQualityOfService(NSQualityOfService(
        options.network_qos.to_ns_quality_of_service(),
    ));

    let delegate = SessionDelegate::new(options);
    // SAFETY: valid configuration, delegate and queue; the session retains them.
    let session = unsafe {
        NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &config,
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        )
    };
    AppleSession { session, delegate }
}

pub(crate) struct PlatformWebSocket {
    task: Retained<NSURLSessionWebSocketTask>,
}

// SAFETY: NSURLSessionTask is thread-safe; completions run on the session queue.
unsafe impl Send for PlatformWebSocket {}
// SAFETY: as above — only thread-safe task methods are called through `&self`.
unsafe impl Sync for PlatformWebSocket {}

impl std::fmt::Debug for PlatformWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformWebSocket").finish_non_exhaustive()
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        // Otherwise the socket stays open inside the session.
        self.task.cancel();
    }
}

impl PlatformWebSocket {
    pub(crate) async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        // Sync helper: no ObjC value lives across the `.await` (future stays Send).
        self.start_send(message)?.await
    }

    fn start_send(&self, message: WsMessage) -> Result<oneshot::Receiver<()>, NetError> {
        autoreleasepool(|_| {
            let ns_msg = match message {
                // Core validated UTF-8; move the buffer into a NoCopy `NSString`.
                WsMessage::Text(bytes) => NSURLSessionWebSocketMessage::initWithString(
                    NSURLSessionWebSocketMessage::alloc(),
                    &bytes_to_nsstring(bytes),
                ),
                WsMessage::Binary(bytes) => NSURLSessionWebSocketMessage::initWithData(
                    NSURLSessionWebSocketMessage::alloc(),
                    &bytes_to_nsdata(bytes),
                ),
                WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Close(_) => {
                    return Err(NetError::Unsupported(
                        "NSURLSessionWebSocketTask control frames are handled by the OS",
                    ));
                }
            };
            let (tx, rx) = oneshot::channel();
            let block = RcBlock::new(move |err: *mut NSError| {
                autoreleasepool(|_| {
                    rt::os_callback(|| {
                        // SAFETY: Foundation passes null or a valid NSError for this call.
                        tx.complete(
                            unsafe { err.as_ref() }.map_or(Ok(()), |e| Err(map_ns_error(e))),
                        );
                    });
                });
            });
            // SAFETY: valid message; the block is copied by the callee and called once.
            unsafe { self.task.sendMessage_completionHandler(&ns_msg, &block) };
            Ok(rx)
        })
    }

    pub(crate) async fn recv(&self) -> Result<WsMessage, NetError> {
        self.start_recv().await
    }

    fn start_recv(&self) -> oneshot::Receiver<WsMessage> {
        autoreleasepool(|_| {
            let (tx, rx) = oneshot::channel();
            let block = RcBlock::new(
                move |msg: *mut NSURLSessionWebSocketMessage, err: *mut NSError| {
                    autoreleasepool(|_| {
                        // SAFETY: Foundation passes null or valid objects for this call.
                        let msg = unsafe { msg.as_ref() };
                        // SAFETY: as above.
                        let err = unsafe { err.as_ref() };
                        rt::os_callback(|| {
                            tx.complete(match (msg, err) {
                                (_, Some(e)) => Err(map_ns_error(e)),
                                (Some(m), None) => ws_message_from_ns(m),
                                (None, None) => {
                                    Err(NetError::Protocol("empty websocket message".into()))
                                }
                            });
                        });
                    });
                },
            );
            // SAFETY: the block is copied by the callee and called at most once.
            unsafe { self.task.receiveMessageWithCompletionHandler(&block) };
            rx
        })
    }

    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "backend contract (awaits elsewhere)"
    )]
    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        autoreleasepool(|_| {
            let data = bytes_to_nsdata(Bytes::copy_from_slice(reason.as_bytes()));
            self.task.cancelWithCloseCode_reason(
                NSURLSessionWebSocketCloseCode(code as isize),
                Some(&data),
            );
        });
        Ok(())
    }
}

/// Immutable `NSData` snapshot — safe to move across threads as `Bytes` owner.
struct ImmNsData(Retained<NSData>);

// SAFETY: built only from a retained immutable `NSData`; bytes are never
// mutated afterward (CFNetwork / Foundation give us immutable buffers).
unsafe impl Send for ImmNsData {}
// SAFETY: as above (read-only).
unsafe impl Sync for ImmNsData {}

impl AsRef<[u8]> for ImmNsData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: immutable snapshot; pointer valid for owner lifetime.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

fn nsdata_to_bytes(data: &NSData) -> Bytes {
    // Retain the immutable `NSData` CFNetwork / Foundation handed us — `copy`
    // would also just bump the retain count for these classes, but retain is
    // the honest ownership transfer into `Bytes`.
    // SAFETY: `data` is a live Objective-C object for this call.
    let owned = unsafe { Retained::retain(std::ptr::from_ref(data).cast_mut()) }
        .expect("net: retain NSData");
    Bytes::from_owner(ImmNsData(owned))
}

/// Zero-copy `NSData` over `bytes`; the deallocator block owns the buffer.
fn bytes_to_nsdata(bytes: Bytes) -> Retained<NSData> {
    let Some(ptr) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) else {
        return NSData::new();
    };
    let len = bytes.len();
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes; // released with the block
    });
    // SAFETY: `ptr..ptr+len` stays valid and unmutated while the block (which
    // owns `bytes`) lives; NSData never writes through a NoCopy buffer.
    unsafe {
        NSData::initWithBytesNoCopy_length_deallocator(NSData::alloc(), ptr, len, Some(&dealloc))
    }
}

/// Zero-copy UTF-8 `NSString` over `bytes` (same ownership pattern as
/// [`bytes_to_nsdata`]): Foundation keeps the UTF-8 buffer instead of
/// converting through UTF-16.
fn bytes_to_nsstring(bytes: Bytes) -> Retained<NSString> {
    let Some(ptr) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) else {
        return NSString::new();
    };
    let len = bytes.len();
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes;
    });
    // SAFETY: `bytes` is valid UTF-8 for the whole `NSString` lifetime (held by
    // `dealloc`); encoding is UTF-8; NoCopy does not mutate the buffer.
    unsafe {
        NSString::initWithBytesNoCopy_length_encoding_deallocator(
            NSString::alloc(),
            ptr,
            len,
            objc2_foundation::NSUTF8StringEncoding,
            Some(&dealloc),
        )
    }
    .expect("net: NSString UTF-8 NoCopy init")
}

fn str_to_nsstring(s: &str) -> Retained<NSString> {
    bytes_to_nsstring(Bytes::copy_from_slice(s.as_bytes()))
}

/// Static `NSString` for common header names.
fn static_header_name(name: &http::HeaderName) -> Option<&'static NSString> {
    Some(match name.as_str() {
        "authorization" => ns_string!("authorization"),
        "cookie" => ns_string!("cookie"),
        "proxy-authorization" => ns_string!("proxy-authorization"),
        "content-type" => ns_string!("content-type"),
        "content-length" => ns_string!("content-length"),
        "content-encoding" => ns_string!("content-encoding"),
        "content-language" => ns_string!("content-language"),
        "content-location" => ns_string!("content-location"),
        "user-agent" => ns_string!("user-agent"),
        "accept" => ns_string!("accept"),
        "accept-encoding" => ns_string!("accept-encoding"),
        "accept-language" => ns_string!("accept-language"),
        _ => return None,
    })
}

fn set_http_header(req: &NSMutableURLRequest, name: &http::HeaderName, value: Option<&NSString>) {
    if let Some(s) = static_header_name(name) {
        req.setValue_forHTTPHeaderField(value, s);
    } else {
        req.setValue_forHTTPHeaderField(value, &str_to_nsstring(name.as_str()));
    }
}

fn clear_http_header(req: &NSMutableURLRequest, name: &http::HeaderName) {
    set_http_header(req, name, None);
}

/// [`BodyControl`] over `NSURLSessionTask` suspend / resume / cancel.
///
/// `BodyControl::set_paused` is level-triggered and may be called concurrently
/// by the delegate and consumer, whereas `NSURLSessionTask`'s `suspend`/`resume`
/// are reference-counted. Serialising transitions behind `paused` keeps the
/// task's suspend count in `{0, 1}` so overlapping flow-control updates cannot
/// double-suspend and deadlock a fast stream.
struct TaskControl {
    task: Retained<NSURLSessionDataTask>,
    paused: Mutex<bool>,
}

// SAFETY: only the thread-safe suspend / resume / cancel are called.
unsafe impl Send for TaskControl {}
// SAFETY: as above.
unsafe impl Sync for TaskControl {}

impl BodyControl for TaskControl {
    fn set_paused(&self, paused: bool) {
        let mut current = crate::util::lock(&self.paused);
        if *current == paused {
            return;
        }
        *current = paused;
        if paused {
            self.task.suspend();
        } else {
            self.task.resume();
        }
    }

    fn cancel(&self) {
        self.task.cancel();
    }
}

fn ws_message_from_ns(msg: &NSURLSessionWebSocketMessage) -> Result<WsMessage, NetError> {
    match msg.r#type() {
        NSURLSessionWebSocketMessageType::String => {
            let s = msg
                .string()
                .ok_or_else(|| NetError::Protocol("websocket text missing".into()))?;
            // Prefer UTF-8 `NSData` (often shared with the string's storage) over
            // a pool `to_str` + `Bytes` copy.
            let data = s
                .dataUsingEncoding(objc2_foundation::NSUTF8StringEncoding)
                .ok_or_else(|| NetError::Protocol("websocket text is not UTF-8".into()))?;
            Ok(WsMessage::Text(nsdata_to_bytes(&data)))
        }
        NSURLSessionWebSocketMessageType::Data => {
            let data = msg
                .data()
                .ok_or_else(|| NetError::Protocol("websocket binary missing".into()))?;
            Ok(WsMessage::Binary(nsdata_to_bytes(&data)))
        }
        other => Err(NetError::Protocol(format!(
            "unknown websocket message type: {other:?}"
        ))),
    }
}

fn parse_response(
    response: &NSURLResponse,
    pool: objc2::rc::AutoreleasePool<'_>,
) -> Result<Head, NetError> {
    let http = response
        .downcast_ref::<NSHTTPURLResponse>()
        .ok_or_else(|| NetError::Protocol("non-HTTP response".into()))?;
    let dict = http.allHeaderFields();
    // SAFETY: HTTP header dictionaries have NSString keys (values checked below).
    let typed: &NSDictionary<NSString, AnyObject> =
        unsafe { &*(std::ptr::from_ref(&*dict).cast()) };
    let headers = RefCell::new(HeaderMap::with_capacity(typed.count()));
    let append = StackBlock::new(|key: NonNull<NSString>, val: NonNull<AnyObject>, _| {
        // SAFETY: Foundation keeps the key live during the callback.
        let key = unsafe { key.as_ref() };
        // SAFETY: Foundation keeps the value live during the callback.
        let val = unsafe { val.as_ref() };
        if let Some(val) = val.downcast_ref::<NSString>() {
            // SAFETY: the `&str`s are used only inside this pool.
            let k = unsafe { key.to_str(pool) };
            // SAFETY: as above.
            let v = unsafe { val.to_str(pool) };
            try_append_header_bytes(&mut headers.borrow_mut(), k.as_bytes(), v.as_bytes());
        }
    });
    typed.enumerateKeysAndObjectsUsingBlock(&append);
    let status = u16::try_from(http.statusCode()).unwrap_or(0);
    // The negotiated protocol is public only through task metrics, after
    // the body (`did_finish_metrics` → `ChunkSender::set_version`).
    Head::new(status, headers.into_inner(), None)
}

/// `NSURLErrorDomain` codes → taxonomy.
fn map_ns_error(err: &NSError) -> NetError {
    let code = err.code();
    match code {
        // `timeoutInterval` is an idle timeout.
        -1001 => NetError::timeout(TimeoutPhase::Idle),
        -999 => NetError::Cancelled,
        -1007 => NetError::TooManyRedirects,
        _ => {
            let desc = autoreleasepool(|pool| {
                let desc = err.localizedDescription();
                // SAFETY: `desc` is an immutable `NSString` held for this pool.
                unsafe { desc.to_str(pool) }.to_owned()
            });
            match code {
                -1003 | -1006 => NetError::Dns(desc),
                -1206..=-1200 => NetError::Tls(desc),
                -1009 | -1004 | -1005 | -1020 => NetError::Connect(desc),
                _ => NetError::backend("NSURLErrorDomain", code as i64, desc),
            }
        }
    }
}

fn static_method(method: &Method) -> Option<&'static NSString> {
    Some(match *method {
        Method::GET => ns_string!("GET"),
        Method::POST => ns_string!("POST"),
        Method::PUT => ns_string!("PUT"),
        Method::DELETE => ns_string!("DELETE"),
        Method::HEAD => ns_string!("HEAD"),
        Method::PATCH => ns_string!("PATCH"),
        Method::OPTIONS => ns_string!("OPTIONS"),
        _ => return None,
    })
}

fn qos_to_network_service(qos: qos::Qos) -> NSURLRequestNetworkServiceType {
    match qos {
        qos::Qos::Background => NSURLRequestNetworkServiceType::NetworkServiceTypeBackground,
        qos::Qos::UserInitiated | qos::Qos::UserInteractive => {
            NSURLRequestNetworkServiceType::NetworkServiceTypeResponsiveData
        }
        _ => NSURLRequestNetworkServiceType::NetworkServiceTypeDefault,
    }
}

fn apply_proxy(config: &NSURLSessionConfiguration, proxy: &ProxyOptions) {
    let custom = match proxy {
        ProxyOptions::System => return,
        // An empty dictionary disables system proxy lookup for this session.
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
                dict.insert(host, &*str_to_nsstring(&url.host));
                dict.insert(port, &NSNumber::numberWithInt(i32::from(url.port)));
            }
        }
        if !c.bypass.is_empty() {
            let parts: Vec<Retained<NSString>> =
                c.bypass.iter().map(|b| str_to_nsstring(b)).collect();
            let refs: Vec<&NSString> = parts.iter().map(|s| &**s).collect();
            dict.insert(
                ns_string!("ExceptionsList"),
                &objc2_foundation::NSArray::from_slice(&refs),
            );
        }
    }
    // SAFETY: NSMutableDictionary is a subclass of NSDictionary.
    let as_dict: &NSDictionary = unsafe { &*(std::ptr::from_ref(&*dict).cast::<NSDictionary>()) };
    // SAFETY: keys / values follow the CFNetwork proxy dictionary schema.
    unsafe { config.setConnectionProxyDictionary(Some(as_dict)) };
}
