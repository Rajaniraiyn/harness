//! `NSURLSession` backend. `unsafe` is objc2 interop; ownership on RAII types.
#![allow(clippy::undocumented_unsafe_blocks)]
#![allow(clippy::multiple_unsafe_ops_per_block)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use block2::{Block, RcBlock};
use bytes::Bytes;
use http::HeaderMap;
use objc2::ClassType;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{
    NSCopying, NSData, NSDictionary, NSError, NSHTTPURLResponse, NSMutableDictionary,
    NSMutableURLRequest, NSNumber, NSObject, NSObjectProtocol, NSOperationQueue,
    NSQualityOfService, NSString, NSURL, NSURLAuthenticationChallenge,
    NSURLAuthenticationMethodServerTrust, NSURLCredential, NSURLRequest, NSURLRequestCachePolicy,
    NSURLRequestNetworkServiceType, NSURLResponse, NSURLSession,
    NSURLSessionAuthChallengeDisposition, NSURLSessionConfiguration, NSURLSessionDataDelegate,
    NSURLSessionDataTask, NSURLSessionDelegate, NSURLSessionResponseDisposition, NSURLSessionTask,
    NSURLSessionTaskDelegate, NSURLSessionWebSocketCloseCode, NSURLSessionWebSocketMessage,
    NSURLSessionWebSocketMessageType, NSURLSessionWebSocketTask, ns_string,
};

use crate::error::NetError;
use crate::options::{CachingBehavior, ClientOptions, HttpVersionPref, ProxyOptions};
use crate::reactor::{BodyStream, ChunkSender, Pressure, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, complete_meta, fail_meta_and_body, lock, request_body,
    status_or_500, try_append_header,
};
use crate::ws::{WsConnection, WsMessage};

struct PendingHttp {
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    body_tx: ChunkSender,
    follow_redirects: bool,
}

struct DelegateIvars {
    pending: Mutex<HashMap<usize, Arc<PendingHttp>>>,
    insecure_skip_verify: bool,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = DelegateIvars]
    #[name = "NetSessionDelegate"]
    struct SessionDelegate;

    unsafe impl NSObjectProtocol for SessionDelegate {}

    unsafe impl NSURLSessionDelegate for SessionDelegate {
        #[unsafe(method(URLSession:didReceiveChallenge:completionHandler:))]
        unsafe fn did_receive_challenge(
            &self,
            _session: &NSURLSession,
            challenge: &NSURLAuthenticationChallenge,
            completion_handler: &Block<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            let is_server_trust = unsafe {
                challenge
                    .protectionSpace()
                    .authenticationMethod()
                    .isEqual(Some(NSURLAuthenticationMethodServerTrust as &AnyObject))
            };
            if self.ivars().insecure_skip_verify && is_server_trust {
                // credentialForTrust: / serverTrust are Security-gated in objc2;
                // call via msg_send so we don't pull in the Security crate.
                let space = challenge.protectionSpace();
                let trust: *mut AnyObject = unsafe { msg_send![&*space, serverTrust] };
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
            let id = task.taskIdentifier();
            let Some(pending) = lock(&self.ivars().pending).remove(&id) else {
                return;
            };

            if let Some(err) = error {
                fail_meta_and_body(&pending.meta_tx, &pending.body_tx, map_ns_error(err));
            } else {
                pending.body_tx.close();
            }
        }

        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        unsafe fn will_redirect(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            _response: &NSHTTPURLResponse,
            request: &NSURLRequest,
            completion_handler: &Block<dyn Fn(*mut NSURLRequest)>,
        ) {
            let id = task.taskIdentifier();
            let follow = lock(&self.ivars().pending)
                .get(&id)
                .map(|p| p.follow_redirects)
                .unwrap_or(false);

            let next = if follow {
                request as *const NSURLRequest as *mut NSURLRequest
            } else {
                std::ptr::null_mut()
            };
            completion_handler.call((next,));
        }
    }

    unsafe impl NSURLSessionDataDelegate for SessionDelegate {
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        unsafe fn did_receive_response(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            response: &NSURLResponse,
            completion_handler: &Block<dyn Fn(NSURLSessionResponseDisposition)>,
        ) {
            let id = task.taskIdentifier();
            if let Some(pending) = lock(&self.ivars().pending).get(&id).cloned() {
                complete_meta(&pending.meta_tx, parse_response(response));
            }
            completion_handler.call((NSURLSessionResponseDisposition::Allow,));
        }

        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn did_receive_data(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            data: &NSData,
        ) {
            // Arc-clone under the lock; copy/push outside to shorten HashMap critical section.
            let id = task.taskIdentifier();
            let pending = lock(&self.ivars().pending).get(&id).cloned();
            if let Some(pending) = pending {
                pending.body_tx.push(nsdata_to_bytes(data));
            }
        }
    }
);

impl SessionDelegate {
    fn new(insecure_skip_verify: bool) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            pending: Mutex::new(HashMap::new()),
            insecure_skip_verify,
        });
        unsafe { msg_send![super(this), init] }
    }

    fn register(&self, id: usize, pending: Arc<PendingHttp>) {
        lock(&self.ivars().pending).insert(id, pending);
    }
}

/// Apple `NSURLSession` client (session created on first I/O).
///
/// # Safety
/// Session + serial delegate queue are used only via documented thread-safe APIs.
struct AppleSession {
    session: Retained<NSURLSession>,
    delegate: Retained<SessionDelegate>,
    _queue: Retained<NSOperationQueue>,
}

pub struct PlatformClient {
    options: ClientOptions,
    session: Mutex<Option<AppleSession>>,
}

// SAFETY: see struct docs.
unsafe impl Send for PlatformClient {}
unsafe impl Sync for PlatformClient {}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        Ok(Self {
            options: options.clone(),
            session: Mutex::new(None),
        })
    }

    fn ensure_session(&self) -> Result<(), NetError> {
        let mut slot = lock(&self.session);
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(self.open_session()?);
        Ok(())
    }

    fn open_session(&self) -> Result<AppleSession, NetError> {
        let options = &self.options;
        let config = match options.caching {
            CachingBehavior::Off => {
                let c = NSURLSessionConfiguration::ephemeralSessionConfiguration();
                c.setURLCache(None);
                c.setRequestCachePolicy(NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData);
                c
            }
            CachingBehavior::BestEffort => {
                // Keep the shared URL cache + protocol cache policy (do not force reload).
                let c = NSURLSessionConfiguration::defaultSessionConfiguration();
                c.setRequestCachePolicy(NSURLRequestCachePolicy::UseProtocolCachePolicy);
                c
            }
        };

        config.setHTTPShouldSetCookies(options.use_cookies);
        config.setHTTPMaximumConnectionsPerHost(options.http_maximum_connections_per_host as isize);
        config.setWaitsForConnectivity(options.waits_for_connectivity);
        config.setAllowsExpensiveNetworkAccess(options.allows_expensive_network_access);
        if let Some(timeout) = options.request_timeout {
            config.setTimeoutIntervalForRequest(timeout.as_secs_f64());
        }
        apply_proxy(&config, &options.proxy);

        let queue = NSOperationQueue::new();
        // Concurrent callbacks are OK: `pending` is Mutex-guarded. Cap keeps
        // delegate fan-in bounded while allowing parallel body delivery.
        let n = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8) as isize)
            .unwrap_or(4);
        queue.setMaxConcurrentOperationCount(n);
        queue.setName(Some(ns_string!("net.nsurlsession")));
        queue.setQualityOfService(qos_to_ns(options.network_qos));

        let delegate = SessionDelegate::new(options.insecure_skip_verify);
        let session = unsafe {
            NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
                &config,
                Some(ProtocolObject::from_ref(&*delegate)),
                Some(&queue),
            )
        };

        Ok(AppleSession {
            session,
            delegate,
            _queue: queue,
        })
    }

    /// Clone session handles under the init mutex, then release — concurrent
    /// `send` calls must not serialize on URL building / task creation.
    fn session_handles(
        &self,
    ) -> Result<(Retained<NSURLSession>, Retained<SessionDelegate>), NetError> {
        self.ensure_session()?;
        let g = lock(&self.session);
        let apple = g.as_ref().expect("session after ensure");
        Ok((apple.session.clone(), apple.delegate.clone()))
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let (session, delegate) = self.session_handles()?;
        let (body_tx, body_rx) = BodyStream::pair_with(StreamLimits::from(&self.options));
        let (meta_tx, meta_rx) = Oneshot::channel();
        let pending = Arc::new(PendingHttp {
            meta_tx: Mutex::new(Some(meta_tx)),
            body_tx,
            follow_redirects: req.options.follow_redirects,
        });

        // ObjC values are !Send — create/resume before `.await`.
        {
            let ns_req = build_url_request(&req, &self.options)?;
            let task = session.dataTaskWithRequest(&ns_req);
            let id = task.taskIdentifier();

            let pressure_task = SendDataTask(task.clone());
            BodyStream::set_pressure_hook_on_sender(&pending.body_tx, move |p| match p {
                Pressure::High => pressure_task.0.suspend(),
                Pressure::Low => pressure_task.0.resume(),
            });

            delegate.register(id, Arc::clone(&pending));
            task.resume();
        }

        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body: body_rx,
        })
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let (session, _) = self.session_handles()?;
        let task = {
            let ns_req = build_url_request(&req, &self.options)?;
            let task = session.webSocketTaskWithRequest(&ns_req);
            task.resume();
            task
        };
        Ok(WsConnection::new(PlatformWebSocket { task }))
    }
}

pub struct PlatformWebSocket {
    task: Retained<NSURLSessionWebSocketTask>,
}

// SAFETY: NSURLSession owns the socket; completions run on the serial queue.
unsafe impl Send for PlatformWebSocket {}
unsafe impl Sync for PlatformWebSocket {}

impl PlatformWebSocket {
    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let task = self.task.clone();
        match message {
            WsMessage::Text(bytes) => {
                let text = std::str::from_utf8(&bytes)
                    .map_err(|e| NetError::Protocol(format!("websocket text utf-8: {e}")))?;
                let s = NSString::from_str(text);
                let ns_msg = NSURLSessionWebSocketMessage::initWithString(
                    NSURLSessionWebSocketMessage::alloc(),
                    &s,
                );
                await_ns_error(move |handler| unsafe {
                    task.sendMessage_completionHandler(&ns_msg, handler);
                })
                .await
            }
            WsMessage::Binary(bytes) => {
                let data = NSData::with_bytes(&bytes);
                let ns_msg = NSURLSessionWebSocketMessage::initWithData(
                    NSURLSessionWebSocketMessage::alloc(),
                    &data,
                );
                await_ns_error(move |handler| unsafe {
                    task.sendMessage_completionHandler(&ns_msg, handler);
                })
                .await
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                Err(NetError::Protocol("use OS ping API for ping/pong".into()))
            }
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                close_task(&task, code, &reason)
            }
        }
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        let task = self.task.clone();
        let (tx, rx) = Oneshot::channel();
        let block = RcBlock::new(
            move |msg: *mut NSURLSessionWebSocketMessage, err: *mut NSError| {
                let result = if !err.is_null() {
                    Err(map_ns_error(unsafe { &*err }))
                } else if msg.is_null() {
                    Err(NetError::Protocol("empty websocket message".into()))
                } else {
                    ws_message_from_ns(unsafe { &*msg })
                };
                tx.complete(result);
            },
        );
        unsafe {
            task.receiveMessageWithCompletionHandler(&block);
        }
        rx.await
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        close_task(&self.task, code, reason)
    }
}

fn await_ns_error<F>(start: F) -> Oneshot<()>
where
    F: FnOnce(&Block<dyn Fn(*mut NSError)>) + Send + 'static,
{
    let (tx, rx) = Oneshot::channel();
    let block = RcBlock::new(move |err: *mut NSError| {
        let result = if err.is_null() {
            Ok(())
        } else {
            Err(map_ns_error(unsafe { &*err }))
        };
        tx.complete(result);
    });
    start(&block);
    rx
}

fn close_task(task: &NSURLSessionWebSocketTask, code: u16, reason: &str) -> Result<(), NetError> {
    let close_code = NSURLSessionWebSocketCloseCode(code as isize);
    let ns_reason = NSString::from_str(reason);
    let data = ns_reason.dataUsingEncoding(objc2_foundation::NSUTF8StringEncoding);
    task.cancelWithCloseCode_reason(close_code, data.as_deref());
    Ok(())
}

/// Immutable `NSData` snapshot — safe to move across threads as `Bytes` owner.
struct ImmNsData(Retained<NSData>);

// SAFETY: built only from `NSData::copy()`; bytes are never mutated afterward.
unsafe impl Send for ImmNsData {}
unsafe impl Sync for ImmNsData {}

/// `NSURLSessionTask::{suspend,resume}` are documented thread-safe.
struct SendDataTask(Retained<NSURLSessionDataTask>);

// SAFETY: only suspend/resume are invoked across threads.
unsafe impl Send for SendDataTask {}
unsafe impl Sync for SendDataTask {}

impl AsRef<[u8]> for ImmNsData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: immutable snapshot; pointer valid for owner lifetime.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

fn nsdata_to_bytes(data: &NSData) -> Bytes {
    Bytes::from_owner(ImmNsData(data.copy()))
}

fn ws_message_from_ns(msg: &NSURLSessionWebSocketMessage) -> Result<WsMessage, NetError> {
    match msg.r#type() {
        NSURLSessionWebSocketMessageType::String => {
            let s = msg
                .string()
                .ok_or_else(|| NetError::Protocol("websocket text missing".into()))?;
            Ok(WsMessage::Text(Bytes::from(s.to_string())))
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

fn build_url_request(
    req: &Request,
    client: &ClientOptions,
) -> Result<Retained<NSMutableURLRequest>, NetError> {
    let url = NSURL::URLWithString(&NSString::from_str(&req.url))
        .ok_or_else(|| NetError::Invalid(format!("invalid url: {}", req.url)))?;

    let ns_req = NSMutableURLRequest::requestWithURL(&url);
    ns_req.setHTTPMethod(&NSString::from_str(req.method.as_str()));
    let cache_policy = match client.caching {
        CachingBehavior::Off => NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData,
        CachingBehavior::BestEffort => NSURLRequestCachePolicy::UseProtocolCachePolicy,
    };
    ns_req.setCachePolicy(cache_policy);
    ns_req.setAllowsCellularAccess(req.options.allows_cellular);
    ns_req.setAllowsConstrainedNetworkAccess(req.options.allows_constrained_network);
    ns_req.setAllowsExpensiveNetworkAccess(req.options.allows_expensive_network);
    ns_req.setHTTPShouldHandleCookies(req.options.use_cookies);
    ns_req.setNetworkServiceType(qos_to_network_service(client.network_qos));
    // CFNetwork negotiates H3 when the server/ALPN allow it once we mark the request capable.
    if matches!(
        client.http_version,
        HttpVersionPref::Auto | HttpVersionPref::Http3
    ) {
        ns_req.setAssumesHTTP3Capable(true);
    }

    if let Some(timeout) = req.options.timeout {
        ns_req.setTimeoutInterval(timeout.as_secs_f64());
    }

    for (name, value) in req.headers.iter() {
        let Ok(v) = value.to_str() else { continue };
        ns_req.setValue_forHTTPHeaderField(
            Some(&NSString::from_str(v)),
            &NSString::from_str(name.as_str()),
        );
    }

    if let Some(body) = request_body(req) {
        ns_req.setHTTPBody(Some(&NSData::with_bytes(body)));
    }

    Ok(ns_req)
}

fn parse_response(response: &NSURLResponse) -> Result<ResponseMeta, NetError> {
    let http = response
        .downcast_ref::<NSHTTPURLResponse>()
        .ok_or_else(|| NetError::Protocol("non-HTTP response".into()))?;

    let status = status_or_500(http.statusCode() as u16);
    let mut headers = HeaderMap::new();
    let dict = http.allHeaderFields();
    let typed: &objc2_foundation::NSDictionary<NSString, AnyObject> =
        unsafe { &*(std::ptr::from_ref(&*dict).cast()) };
    let (keys, values) = typed.to_vecs();

    for (key, val) in keys.into_iter().zip(values) {
        let Some(val) = val.downcast_ref::<NSString>() else {
            continue;
        };
        try_append_header(&mut headers, &key.to_string(), &val.to_string());
    }

    Ok((status, headers, HttpVersion::Unknown))
}

fn map_ns_error(err: &NSError) -> NetError {
    let code = err.code();
    let desc = err.localizedDescription().to_string();
    match code {
        -1001 => NetError::Timeout,
        -999 => NetError::Cancelled,
        -1003 | -1006 => NetError::Dns(desc),
        -1206..=-1200 => NetError::Tls(desc),
        -1009 | -1004 | -1005 => NetError::Offline(desc),
        _ => NetError::Io(format!("{desc} (code {code})")),
    }
}

fn qos_to_ns(qos: qos::Qos) -> NSQualityOfService {
    match qos {
        qos::Qos::UserInteractive => NSQualityOfService::UserInteractive,
        qos::Qos::UserInitiated => NSQualityOfService::UserInitiated,
        qos::Qos::Default => NSQualityOfService::Default,
        qos::Qos::Utility => NSQualityOfService::Utility,
        qos::Qos::Background => NSQualityOfService::Background,
    }
}

fn qos_to_network_service(qos: qos::Qos) -> NSURLRequestNetworkServiceType {
    match qos {
        qos::Qos::Background => NSURLRequestNetworkServiceType::NetworkServiceTypeBackground,
        qos::Qos::UserInitiated | qos::Qos::UserInteractive => {
            NSURLRequestNetworkServiceType::NetworkServiceTypeResponsiveData
        }
        qos::Qos::Utility | qos::Qos::Default => {
            NSURLRequestNetworkServiceType::NetworkServiceTypeDefault
        }
    }
}

fn apply_proxy(config: &NSURLSessionConfiguration, proxy: &ProxyOptions) {
    match proxy {
        ProxyOptions::System => {}
        ProxyOptions::None => {
            // Empty dictionary disables system proxy lookup for this session.
            let empty = NSDictionary::<AnyObject, AnyObject>::new();
            unsafe {
                config.setConnectionProxyDictionary(Some(&empty));
            }
        }
        ProxyOptions::Custom {
            http,
            https,
            bypass,
        } => {
            let dict = NSMutableDictionary::<NSString, AnyObject>::new();
            if let Some(url) = http.as_deref().and_then(parse_proxy_host_port) {
                let enable = NSNumber::numberWithBool(true);
                let host = NSString::from_str(&url.0);
                let port = NSNumber::numberWithInt(i32::from(url.1));
                dict.insert(ns_string!("HTTPEnable"), &enable);
                dict.insert(ns_string!("HTTPProxy"), &host);
                dict.insert(ns_string!("HTTPPort"), &port);
            }
            if let Some(url) = https.as_deref().and_then(parse_proxy_host_port) {
                let enable = NSNumber::numberWithBool(true);
                let host = NSString::from_str(&url.0);
                let port = NSNumber::numberWithInt(i32::from(url.1));
                dict.insert(ns_string!("HTTPSEnable"), &enable);
                dict.insert(ns_string!("HTTPSProxy"), &host);
                dict.insert(ns_string!("HTTPSPort"), &port);
            }
            if let Some(b) = bypass.as_deref() {
                // Semicolon / comma separated host list — CFNetwork ExceptionsList shape.
                let parts: Vec<Retained<NSString>> = b
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(NSString::from_str)
                    .collect();
                if !parts.is_empty() {
                    let refs: Vec<&NSString> = parts.iter().map(|s| &**s).collect();
                    let arr = objc2_foundation::NSArray::from_slice(&refs);
                    dict.insert(ns_string!("ExceptionsList"), &arr);
                }
            }
            let as_dict: &NSDictionary =
                unsafe { &*(std::ptr::from_ref(&*dict).cast::<NSDictionary>()) };
            unsafe {
                config.setConnectionProxyDictionary(Some(as_dict));
            }
        }
    }
}

/// Parse `host:port`, `http://host:port`, or bare `host` (default 8080).
fn parse_proxy_host_port(raw: &str) -> Option<(String, u16)> {
    let s = raw
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    if s.is_empty() {
        return None;
    }
    if let Some((host, port)) = s.rsplit_once(':') {
        let port: u16 = port.parse().ok()?;
        if !host.is_empty() {
            return Some((host.to_string(), port));
        }
    }
    Some((s.to_string(), 8080))
}
