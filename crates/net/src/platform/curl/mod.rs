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
//! ([`gate::since`]); `WebSockets` (feature `ws`) also need a libcurl built
//! with them.

mod ffi;
pub(crate) mod gate;
mod reactor;
mod transfer;
#[cfg(feature = "ws")]
mod ws;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use reactor::{Cmd, Control, Handle, Reactor};

use crate::error::NetError;
use crate::exchange::ChunkSender;
use crate::options::ClientOptions;
#[cfg(feature = "ws")]
use crate::transport::{BoxFuture, WsTransport};
use crate::transport::{Prepared, Transport};

/// Reactor thread stack: curl + TLS callbacks are shallow.
const REACTOR_STACK: usize = 512 * 1024;

/// A process-unique transfer / socket id.
fn next_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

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
            && r.handle.running()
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
        // Owns the multi: freed even if the thread never starts.
        let (reactor, handle) = Reactor::new(api, Arc::clone(&self.options))?;
        let qos = self.options.network_qos;
        let thread = thread::Builder::new()
            .name("net-curl".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || {
                let _ = qos::set_current(qos);
                reactor.run();
            })
            .map_err(NetError::from)?;
        Ok(Running {
            handle,
            thread: Some(thread),
        })
    }
}

impl Transport for Curl {
    fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let handle = self.handle()?;
        let id = next_id();
        let tb = transfer::transfer(ffi::api()?, &self.options, id, req, 0, tx.clone())?;
        tx.set_control(Arc::new(Control {
            id,
            handle: Arc::clone(&handle),
        }));
        handle.post(Cmd::Start(tb))
    }

    #[cfg(feature = "ws")]
    fn connect_ws(
        &self,
        req: Prepared,
    ) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
        ws::connect(self, &req)
    }

    fn learns_alt_svc(&self) -> bool {
        true
    }

    fn warm_up(&self) {
        // A failure is kept for the first request to report.
        let _ = ffi::api();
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
