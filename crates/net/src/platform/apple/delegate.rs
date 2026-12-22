//! The session delegate: per-task state, redirect policy, response heads,
//! body bytes, metrics and completion, all on the serial delegate queue.
//!
//! Every callback runs inside an autorelease pool and
//! [`crate::rtx::os_callback`], so a panic never unwinds into Foundation;
//! completion handlers Foundation hands us are always called.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::http::{HeaderMap, HeaderName, Method};
use crate::url::Url;
use block2::{Block, StackBlock};
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{AutoreleasePool, Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool};
use objc2::{AnyThread, ClassType, DefinedClass, define_class, msg_send};
use objc2_foundation::{
    NSData, NSError, NSHTTPURLResponse, NSMutableCopying, NSObject, NSObjectProtocol, NSString,
    NSURLAuthenticationChallenge, NSURLCredential, NSURLRequest, NSURLResponse, NSURLSession,
    NSURLSessionAuthChallengeDisposition, NSURLSessionDataDelegate, NSURLSessionDataTask,
    NSURLSessionDelegate, NSURLSessionResponseDisposition, NSURLSessionTask,
    NSURLSessionTaskDelegate, NSURLSessionTaskMetrics, ns_string,
};
#[cfg(feature = "ws")]
use objc2_foundation::{NSURLSessionWebSocketDelegate, NSURLSessionWebSocketTask};

use super::bridge::{self, byte_range, bytes_from_nsdata, nn_ref, nsstring, utf8};
use super::map::{self, Domain};
use crate::error::NetError;
use crate::exchange::{BodyControl, COALESCE_MAX, ChunkSender, Head, HeadInfo, Pushed};
use crate::policy::{self, Redirect, Redirects};
#[cfg(feature = "ws")]
use crate::util::oneshot;
use crate::util::{self, Table};

/// One HTTP exchange the delegate is serving.
pub(super) struct PendingHttp {
    /// The core's side of the exchange.
    pub(super) tx: ChunkSender,
    /// The request's redirect policy.
    pub(super) redirects: Redirects,
    /// Names whose values the caller marked sensitive (stripped with
    /// [`policy::CREDENTIAL_HEADERS`] when a redirect changes origin).
    pub(super) sensitive: Vec<HeaderName>,
    /// The current request of the redirect chain.
    pub(super) hop: Mutex<Hop>,
}

impl PendingHttp {
    /// The current hop's URL once a redirect was followed.
    fn redirected_url(&self) -> Option<Url> {
        let hop = util::lock(&self.hop);
        (hop.count > 0).then(|| hop.url.clone())
    }
}

/// The current request of a redirect chain.
#[derive(Debug)]
pub(super) struct Hop {
    /// Redirects followed so far.
    pub(super) count: u32,
    /// Method of the current request.
    pub(super) method: Method,
    /// URL of the current request.
    pub(super) url: Url,
}

/// Names of `headers` with a value marked sensitive that the fixed
/// credential list does not already cover.
pub(super) fn sensitive_names(headers: &HeaderMap) -> Vec<HeaderName> {
    let mut names: Vec<HeaderName> = headers
        .iter()
        .filter(|(n, v)| v.is_sensitive() && !policy::CREDENTIAL_HEADERS.contains(n))
        .map(|(n, _)| n.clone())
        .collect();
    names.dedup();
    names
}

/// The delegate's state.
pub(super) struct Ivars {
    /// HTTP exchanges by `taskIdentifier`.
    pending: Mutex<Table<Arc<PendingHttp>>>,
    /// WebSocket tasks awaiting `didOpenWithProtocol:` (or failure).
    #[cfg(feature = "ws")]
    opening: Mutex<Table<oneshot::Sender<()>>>,
    /// Trust any server certificate.
    accept_invalid_certs: bool,
}

impl Ivars {
    /// The HTTP exchange table.
    pub(super) fn pending(&self) -> MutexGuard<'_, Table<Arc<PendingHttp>>> {
        util::lock(&self.pending)
    }

    /// The WebSocket handshake table.
    #[cfg(feature = "ws")]
    pub(super) fn opening(&self) -> MutexGuard<'_, Table<oneshot::Sender<()>>> {
        util::lock(&self.opening)
    }

    /// The exchange `task` serves.
    fn get(&self, task: &NSURLSessionTask) -> Option<Arc<PendingHttp>> {
        self.pending()
            .get_mut(task.taskIdentifier())
            .map(|p| Arc::clone(p))
    }
}

/// `SecTrustRef`'s pointee, typed only so `msg_send!` checks the
/// `^{__SecTrust=}` encoding without the Security crate.
#[repr(C)]
struct SecTrust {
    /// Opaque.
    _opaque: [u8; 0],
}

// SAFETY: `SecTrustRef` is `struct __SecTrust *`, encoded `^{__SecTrust=}`.
unsafe impl RefEncode for SecTrust {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__SecTrust", &[]));
}

define_class!(
    /// `NSURLSession{,Task,Data,WebSocket}Delegate` over [`Ivars`].
    // SAFETY: `NSObject` has no subclassing requirements; `Drop` is not
    // implemented and the ivars are thread-safe (mutex-guarded).
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    #[name = "HarnessNetSessionDelegate"]
    pub(super) struct SessionDelegate;

    // SAFETY: `NSObjectProtocol` has no extra requirements.
    unsafe impl NSObjectProtocol for SessionDelegate {}

    // SAFETY: the signature matches `URLSession:didReceiveChallenge:completionHandler:`.
    unsafe impl NSURLSessionDelegate for SessionDelegate {
        /// Server trust: accept any certificate when configured to;
        /// everything else gets the system's handling.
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
                let credential =
                    crate::rtx::os_callback(|| self.trust_credential(challenge)).flatten();
                match credential {
                    Some(cred) => completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::UseCredential,
                        Retained::as_ptr(&cred).cast_mut(),
                    )),
                    None => completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                        std::ptr::null_mut(),
                    )),
                }
            });
        }
    }

    // SAFETY: the signatures match `NSURLSessionTaskDelegate`'s methods.
    unsafe impl NSURLSessionTaskDelegate for SessionDelegate {
        /// The end of a task: close or fail its exchange, or settle a
        /// WebSocket that ended before its handshake.
        #[unsafe(method(URLSession:task:didCompleteWithError:))]
        fn task_completed(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            error: Option<&NSError>,
        ) {
            autoreleasepool(|pool| {
                crate::rtx::os_callback(|| self.completed(task, error, pool));
            });
        }

        /// One redirect hop under the core's policy (`nil` = deliver the 3xx).
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        fn will_redirect(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            response: &NSHTTPURLResponse,
            request: &NSURLRequest,
            completion_handler: &Block<dyn Fn(*mut NSURLRequest)>,
        ) {
            autoreleasepool(|pool| {
                let next = crate::rtx::os_callback(|| {
                    let pending = self.ivars().get(task)?;
                    redirect_request(&pending, task, response, request, pool)
                })
                .flatten();
                let ptr = next
                    .as_deref()
                    .map_or(std::ptr::null_mut(), |r| std::ptr::from_ref(r).cast_mut());
                completion_handler.call((ptr,));
            });
        }

        /// The negotiated protocol (runs before `didCompleteWithError:`,
        /// so the body is still open).
        #[unsafe(method(URLSession:task:didFinishCollectingMetrics:))]
        fn did_finish_metrics(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionTask,
            metrics: &NSURLSessionTaskMetrics,
        ) {
            autoreleasepool(|pool| {
                crate::rtx::os_callback(|| {
                    let Some(pending) = self.ivars().get(task) else {
                        return;
                    };
                    let name = metrics
                        .transactionMetrics()
                        .lastObject()
                        .and_then(|t| t.networkProtocolName());
                    // SAFETY: `name` is retained for the rest of this
                    // innermost pool and immutable.
                    let version = name
                        .as_deref()
                        .and_then(|n| policy::alpn_version(unsafe { utf8(n, pool) }));
                    if let Some(version) = version {
                        pending.tx.set_version(version);
                    }
                });
            });
        }
    }

    // SAFETY: the signature matches `URLSession:webSocketTask:didOpenWithProtocol:`.
    #[cfg(feature = "ws")]
    unsafe impl NSURLSessionWebSocketDelegate for SessionDelegate {
        /// The upgrade succeeded.
        #[unsafe(method(URLSession:webSocketTask:didOpenWithProtocol:))]
        fn ws_opened(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionWebSocketTask,
            _protocol: Option<&NSString>,
        ) {
            autoreleasepool(|_| {
                crate::rtx::os_callback(|| {
                    let opening = self.ivars().opening().remove(task.taskIdentifier());
                    if let Some(opened) = opening {
                        opened.complete(Ok(()));
                    }
                });
            });
        }
    }

    // SAFETY: the signatures match `NSURLSessionDataDelegate`'s methods.
    unsafe impl NSURLSessionDataDelegate for SessionDelegate {
        /// The final head (after any redirects followed).
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        fn did_receive_response(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            response: &NSURLResponse,
            completion_handler: &Block<dyn Fn(NSURLSessionResponseDisposition)>,
        ) {
            autoreleasepool(|pool| {
                crate::rtx::os_callback(|| {
                    let Some(pending) = self.ivars().get(task) else {
                        return;
                    };
                    match parse_response(response, pool) {
                        Ok(head) => {
                            let info = HeadInfo {
                                url: pending.redirected_url(),
                                // CFNetwork decodes gzip / deflate / br
                                // whatever `Accept-Encoding` said.
                                decoded: true,
                                ..HeadInfo::default()
                            };
                            pending.tx.respond_with(head, info);
                        }
                        Err(e) => pending.tx.fail(e),
                    }
                });
                completion_handler.call((NSURLSessionResponseDisposition::Allow,));
            });
        }

        /// Body bytes, in order (the queue is serial).
        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn did_receive_data(
            &self,
            _session: &NSURLSession,
            task: &NSURLSessionDataTask,
            data: &NSData,
        ) {
            autoreleasepool(|_| {
                crate::rtx::os_callback(|| {
                    if let Some(pending) = self.ivars().get(task) {
                        push_data(&pending.tx, data);
                    }
                });
            });
        }
    }
);

impl SessionDelegate {
    /// A delegate with empty tables.
    pub(super) fn new(accept_invalid_certs: bool) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars {
            pending: Mutex::new(Table::default()),
            #[cfg(feature = "ws")]
            opening: Mutex::new(Table::default()),
            accept_invalid_certs,
        });
        // SAFETY: `NSObject`'s designated initialiser on a fresh allocation.
        unsafe { msg_send![super(this), init] }
    }

    /// The credential that trusts the presented chain, when configured
    /// to and the challenge is for server trust.
    fn trust_credential(
        &self,
        challenge: &NSURLAuthenticationChallenge,
    ) -> Option<Retained<NSURLCredential>> {
        if !self.ivars().accept_invalid_certs {
            return None;
        }
        let space = challenge.protectionSpace();
        let server_trust = ns_string!("NSURLAuthenticationMethodServerTrust");
        if !space.authenticationMethod().isEqualToString(server_trust) {
            return None;
        }
        // `serverTrust` / `credentialForTrust:` are Security-gated in
        // objc2-foundation; sent directly to avoid the Security crate.
        // SAFETY: `serverTrust` takes no arguments and returns a +0
        // `SecTrustRef` (non-null for server-trust challenges).
        let trust: *mut SecTrust = unsafe { msg_send![&*space, serverTrust] };
        if trust.is_null() {
            return None;
        }
        // SAFETY: `credentialForTrust:` takes the `SecTrustRef` above and
        // returns an autoreleased credential, retained here.
        unsafe { msg_send![NSURLCredential::class(), credentialForTrust: trust] }
    }

    /// `didCompleteWithError:` for `task`.
    fn completed(
        &self,
        task: &NSURLSessionTask,
        error: Option<&NSError>,
        pool: AutoreleasePool<'_>,
    ) {
        let id = task.taskIdentifier();
        #[cfg(feature = "ws")]
        self.never_opened(id, error, pool);
        let pending = self.ivars().pending().remove(id);
        if let Some(pending) = pending {
            match error {
                Some(err) => pending.tx.fail(ns_error(err, pool)),
                None => pending.tx.close(),
            }
        }
    }

    /// A WebSocket ending before it opened: a rejected upgrade, a transport
    /// failure or a cancel.
    #[cfg(feature = "ws")]
    fn never_opened(&self, id: usize, error: Option<&NSError>, pool: AutoreleasePool<'_>) {
        // Out of the lock before completing (that wakes a task).
        let opening = self.ivars().opening().remove(id);
        if let Some(opened) = opening {
            opened.complete(Err(error.map_or_else(
                || NetError::Protocol("websocket closed before the handshake".into()),
                |e| ns_error(e, pool),
            )));
        }
    }
}

/// Queue one `didReceiveData:` payload.
///
/// Small payloads are copied range by range (`enumerateByteRanges` never
/// flattens `CFNetwork`'s discontiguous dispatch data); large ones are kept
/// as one zero-copy [`bytes::Bytes`] over an immutable `NSData`.
fn push_data(tx: &ChunkSender, data: &NSData) {
    if data.is_empty() {
        return;
    }
    if data.len() >= COALESCE_MAX {
        tx.push(bytes_from_nsdata(data));
        return;
    }
    let block = StackBlock::new(
        |bytes: NonNull<c_void>, range: objc2_foundation::NSRange, stop: NonNull<Bool>| {
            if range.length == 0 {
                return;
            }
            // SAFETY: Foundation passes `range.length` readable bytes at `bytes`
            // for the duration of this call.
            let slice = unsafe { byte_range(bytes, range.length) };
            if tx.push(slice) == Pushed::Closed {
                // SAFETY: `stop` is Foundation's out-flag for this enumeration.
                unsafe { stop.as_ptr().write(Bool::YES) };
            }
        },
    );
    data.enumerateByteRangesUsingBlock(&block);
}

/// Apply the core redirect policy to one hop; `None` delivers the 3xx.
fn redirect_request(
    pending: &PendingHttp,
    task: &NSURLSessionTask,
    response: &NSHTTPURLResponse,
    request: &NSURLRequest,
    pool: AutoreleasePool<'_>,
) -> Option<Retained<NSURLRequest>> {
    let url = request.URL()?.absoluteString()?;
    // SAFETY: `url` is retained and immutable for the rest of this
    // innermost pool; the view is parsed into an owned `Url` at once.
    let to: Url = unsafe { utf8(&url, pool) }.parse().ok()?;
    let mut hop = util::lock(&pending.hop);
    let status = u16::try_from(response.statusCode()).unwrap_or(0);
    match policy::redirect(
        pending.redirects,
        hop.count,
        status,
        &hop.method,
        &hop.url,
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
            let next = request.mutableCopy();
            next.setHTTPMethod(&nsstring(method.as_str()));
            if drop_body {
                next.setHTTPBody(None);
                for name in &policy::BODY_HEADERS {
                    next.setValue_forHTTPHeaderField(None, &nsstring(name.as_str()));
                }
            }
            if strip_credentials {
                for name in policy::CREDENTIAL_HEADERS.iter().chain(&pending.sensitive) {
                    next.setValue_forHTTPHeaderField(None, &nsstring(name.as_str()));
                }
            }
            *hop = Hop {
                count: hop.count + 1,
                method,
                url: to,
            };
            Some(Retained::into_super(next))
        }
    }
}

/// An `NSHTTPURLResponse` → [`Head`] (the version arrives later, from the
/// task metrics).
fn parse_response(response: &NSURLResponse, pool: AutoreleasePool<'_>) -> Result<Head, NetError> {
    let http = response
        .downcast_ref::<NSHTTPURLResponse>()
        .ok_or_else(|| NetError::Protocol("non-HTTP response".into()))?;
    let fields = http.allHeaderFields();
    let headers = RefCell::new(HeaderMap::new());
    let overflow = Cell::new(false);
    let append = StackBlock::new(
        |key: NonNull<AnyObject>, value: NonNull<AnyObject>, stop: NonNull<Bool>| {
            // SAFETY: Foundation keeps the key alive for this callback.
            let key = unsafe { nn_ref(key) };
            // SAFETY: as above, the value.
            let value = unsafe { nn_ref(value) };
            let (Some(key), Some(value)) = (
                key.downcast_ref::<NSString>(),
                value.downcast_ref::<NSString>(),
            ) else {
                return;
            };
            // SAFETY: both strings outlive this callback, inside the innermost
            // pool; the views are copied into the map at once.
            let k = unsafe { utf8(key, pool) };
            // SAFETY: as above.
            let v = unsafe { utf8(value, pool) };
            if util::try_append_header_bytes(&mut headers.borrow_mut(), k.as_bytes(), v.as_bytes())
                .is_err()
            {
                overflow.set(true);
                // SAFETY: `stop` is Foundation's out-flag for this enumeration.
                unsafe { stop.as_ptr().write(Bool::YES) };
            }
        },
    );
    fields.enumerateKeysAndObjectsUsingBlock(&append);
    if overflow.get() {
        return Err(util::head_too_large());
    }
    let status = u16::try_from(http.statusCode()).unwrap_or(0);
    Head::new(status, headers.into_inner(), None)
}

/// An `NSError` → [`NetError`] by domain and code.
pub(super) fn ns_error(err: &NSError, pool: AutoreleasePool<'_>) -> NetError {
    let domain = err.domain();
    let domain = match bridge::owned_string(&domain, pool).as_str() {
        "NSURLErrorDomain" => Domain::Url,
        "NSPOSIXErrorDomain" => Domain::Posix,
        _ => Domain::Other,
    };
    map::ns_error(domain, err.code(), || {
        bridge::owned_string(&err.localizedDescription(), pool)
    })
}

/// [`BodyControl`] over a data task's `suspend` / `resume` / `cancel`
/// (thread-safe on `NSURLSessionTask`).
///
/// `set_paused` is level-triggered and may race between the delegate and
/// the consumer, while `suspend` / `resume` are counted. Transitions are
/// serialised behind `paused`, keeping the task's suspend count in
/// `{0, 1}`: overlapping updates can neither double-suspend (a stall) nor
/// over-resume.
pub(super) struct TaskControl {
    /// The task.
    pub(super) task: Retained<NSURLSessionDataTask>,
    /// The level last applied.
    pub(super) paused: Mutex<bool>,
}

// SAFETY: only the thread-safe `suspend`, `resume`, `cancel` and
// `taskIdentifier` are called, from any thread.
unsafe impl Send for TaskControl {}
// SAFETY: as above.
unsafe impl Sync for TaskControl {}

impl BodyControl for TaskControl {
    fn set_paused(&self, paused: bool) {
        let mut current = util::lock(&self.paused);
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
