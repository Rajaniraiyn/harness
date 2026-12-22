//! libcurl backend (`dlopen`, no link-time dependency).
//!
//! One reactor thread per client starts on first use and owns the curl
//! multi and its easy handles; HTTP and `WebSockets` share it
//! ([`reactor`]). Redirects are followed here, not by curl: each hop is a
//! new easy built from [`crate::policy::next_hop`], so credentials stay on
//! their origin on every curl version (CVE-2022-27776) and the proxy
//! route is decided per hop.
//!
//! Floor: libcurl 7.68 with asynchronous DNS; a library that is not is
//! skipped for the next candidate name, and [`NetError::Unsupported`] only
//! when none qualifies. Newer features are gated by version
//! ([`gate::since`]); `WebSockets` also need a build with `ws`.

mod ffi;
pub(crate) mod gate;
mod reactor;
mod transfer;
mod ws;

#[cfg(test)]
mod tests;

use std::ffi::{c_long, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

use ffi::{
    CURLMOPT_MAX_HOST_CONNECTIONS, CURLOPT_CONNECT_ONLY, CURLOPT_HTTPHEADER, CURLOPT_PRIVATE, Easy,
    SList,
};
use reactor::{Cmd, Control, Handle, MultiPtr, Reactor};
use transfer::Jar;
use ws::{Ws, WsState};

use crate::error::{NetError, TimeoutPhase};
use crate::exchange::ChunkSender;
use crate::options::ClientOptions;
use crate::transport::{BoxFuture, Prepared, Transport, WsTransport};
use crate::util::oneshot;

/// Reactor thread stack: curl + TLS callbacks are shallow.
const REACTOR_STACK: usize = 512 * 1024;

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

struct Running {
    handle: Arc<Handle>,
    thread: Option<JoinHandle<()>>,
}

/// The libcurl [`Transport`]: lazy, no thread until the first request.
pub(crate) struct Curl {
    options: Arc<ClientOptions>,
    running: Mutex<Option<Running>>,
}

impl std::fmt::Debug for Curl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Curl").finish_non_exhaustive()
    }
}

impl Curl {
    /// A transport for `options`. libcurl (and the ~25 libraries it pulls
    /// in) loads with the first request, which reports [`NetError::Io`] when
    /// there is none and [`NetError::Unsupported`] when none qualifies.
    pub(crate) fn open(options: &Arc<ClientOptions>) -> Self {
        Self {
            options: Arc::clone(options),
            running: Mutex::new(None),
        }
    }

    /// The running reactor, started on first use (and again after its
    /// multi failed: it stopped its wakeups first).
    fn handle(&self) -> Result<Arc<Handle>, NetError> {
        let mut slot = crate::util::lock(&self.running);
        if let Some(r) = slot.as_ref()
            && r.handle.wake().is_some()
        {
            return Ok(Arc::clone(&r.handle));
        }
        if let Some(t) = slot.take().and_then(|mut r| r.thread.take()) {
            let _ = t.join();
        }
        let r = self.spawn_reactor(ffi::api()?)?;
        let handle = Arc::clone(&r.handle);
        *slot = Some(r);
        Ok(handle)
    }

    fn spawn_reactor(&self, api: &'static ffi::Api) -> Result<Running, NetError> {
        // SAFETY: plain constructor.
        let multi = unsafe { (api.multi_init)() };
        let multi = NonNull::new(multi).ok_or_else(|| NetError::io("curl_multi_init failed"))?;
        if let Some(n) = self.options.max_connections_per_host {
            let n = c_long::try_from(n.get()).unwrap_or(c_long::MAX);
            // SAFETY: CURLMOPT_MAX_HOST_CONNECTIONS takes a `long`.
            let _ = unsafe { (api.multi_setopt)(multi.as_ptr(), CURLMOPT_MAX_HOST_CONNECTIONS, n) };
        }
        let (tx, rx) = mpsc::channel();
        let handle = Arc::new(Handle {
            api,
            cmd: tx,
            wake: Mutex::new(Some(MultiPtr(multi))),
        });
        // Owns the multi from here: freed even if the thread never starts.
        let reactor = Reactor::new(
            api,
            Arc::clone(&self.options),
            MultiPtr(multi),
            Arc::clone(&handle),
        );
        let qos = self.options.network_qos;
        let thread = thread::Builder::new()
            .name("net-curl".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || {
                let _ = qos::set_current(qos);
                reactor.run(&rx);
            })
            .map_err(NetError::from)?;
        Ok(Running {
            handle,
            thread: Some(thread),
        })
    }

    async fn connect(
        handle: Arc<Handle>,
        easy: Easy,
        headers: SList,
        req: Prepared,
    ) -> Result<Box<dyn WsTransport>, NetError> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        // SAFETY: an opaque id value, never dereferenced.
        unsafe { easy.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
        let (reply, rx) = oneshot::channel();
        let connect = req.timeouts.connect;
        handle.post(Cmd::WsConnect(Box::new(Ws {
            easy,
            id,
            jar: Jar::of(&req),
            state: WsState::Connecting {
                headers,
                reply,
                handle: Arc::clone(&handle),
                max_message: usize::try_from(req.max_ws_message).unwrap_or(usize::MAX),
            },
        })))?;
        // Dropped before the handshake resolved (the core's total timeout):
        // detach the easy instead of letting it connect on.
        let pending = PendingWs {
            id,
            handle: &handle,
        };
        // curl's connect timeout ends with TCP / TLS, and a connect-only
        // handle has no idle bound: the whole handshake runs under the
        // connect budget.
        let outcome = crate::rtx::timeout(connect, rx).await;
        let Ok(socket) = outcome else {
            return Err(NetError::timeout(TimeoutPhase::Connect));
        };
        let socket = socket?;
        std::mem::forget(pending);
        Ok(Box::new(socket))
    }

    fn prepare_ws(&self, req: &Prepared) -> Result<(Arc<Handle>, Easy, SList), NetError> {
        let api = ffi::api()?;
        if api.ws_send.is_none() || api.ws_recv.is_none() {
            return Err(NetError::Unsupported(
                "libcurl WebSockets (need curl ≥ 7.86 built with ws)",
            ));
        }
        let handle = self.handle()?;
        let easy = Easy::new(api)?;
        let headers = SList::from_headers(api, &req.headers)?;
        easy.set_url(req.url.as_str())?;
        easy.long(CURLOPT_CONNECT_ONLY, 2)?;
        if !headers.raw.is_null() {
            // SAFETY: the slist is owned by the `Ws` entry, freed after the
            // option is cleared (`ws_connected`) or the easy is dropped.
            unsafe { easy.ptr(CURLOPT_HTTPHEADER, headers.raw) }?;
        }
        // A connect-only handle would trip LOW_SPEED once idle: no idle bound.
        easy.timeouts(req.timeouts.connect, None)?;
        transfer::common(&self.options, &easy, req)?;
        Ok((handle, easy, headers))
    }
}

impl Transport for Curl {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let handle = self.handle()?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let tb = transfer::transfer(ffi::api()?, &self.options, id, req, 0, tx.clone())?;
        tx.set_control(Arc::new(Control {
            id,
            handle: Arc::clone(&handle),
        }));
        handle.post(Cmd::Start(tb))
    }

    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        match self.prepare_ws(&req) {
            Ok((handle, easy, headers)) => Box::pin(Self::connect(handle, easy, headers, req)),
            Err(e) => Box::pin(std::future::ready(Err(e))),
        }
    }

    fn learns_alt_svc(&self) -> bool {
        true
    }

    fn warm_up(&self) {
        // A failure is kept for the first request to report.
        let _ = ffi::api();
    }
}

/// Aborts a `WebSocket` handshake whose future was dropped.
struct PendingWs<'a> {
    id: usize,
    handle: &'a Handle,
}

impl Drop for PendingWs<'_> {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::WsDrop(self.id));
    }
}

impl Drop for Curl {
    fn drop(&mut self) {
        let running = self
            .running
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut r) = running else {
            return;
        };
        let _ = r.handle.post(Cmd::Shutdown);
        // Only this client and the reactor hold the handle: nothing is in
        // flight and the reactor exits now. Otherwise live bodies / sockets
        // keep it running until the last one ends; don't block on that.
        if Arc::strong_count(&r.handle) <= 2
            && let Some(t) = r.thread.take()
        {
            let _ = t.join();
        }
    }
}
