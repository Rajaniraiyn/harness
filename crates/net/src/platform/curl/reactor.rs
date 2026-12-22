//! The reactor thread: owns the curl multi, its easy handles and the
//! share handles. Other threads post a [`Cmd`] and call the thread-safe
//! `curl_multi_wakeup`; the reactor sleeps in `curl_multi_poll` until
//! curl's timer, a socket event or a wakeup, and polls upgraded
//! `WebSockets` as extra descriptors.

use std::collections::BTreeMap;
use std::ffi::{c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;

use super::ffi::{
    Api, CURL_LOCK_DATA_COOKIE, CURL_LOCK_DATA_SSL_SESSION, CURLE_ABORTED_BY_CALLBACK, CURLE_OK,
    CURLINFO_OS_ERRNO, CURLINFO_PRIVATE, CURLINFO_RESPONSE_CODE, CURLMSG_DONE, CURLOPT_HTTPHEADER,
    CURLPAUSE_CONT, CURLSHOPT_SHARE, CurlCode, RawEasy, RawMulti, RawShare, WaitFd, map_code,
};
use super::transfer::{Intake, Jar, NextHop, TransferBox, transfer};
use super::ws::{CurlWs, Inbox, Ws, WsOp, WsOpen, WsState};
use crate::error::NetError;
use crate::exchange::BodyControl;
use crate::options::ClientOptions;

/// Commands one turn applies before it serves I/O.
const COMMANDS_PER_TURN: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct MultiPtr(pub(super) NonNull<c_void>);

// SAFETY: other threads call only `curl_multi_wakeup` through it, which
// libcurl documents as thread-safe; `Handle::wake` excludes use after
// `curl_multi_cleanup`.
unsafe impl Send for MultiPtr {}

/// Cross-thread handle to a running reactor.
pub(super) struct Handle {
    pub(super) api: &'static Api,
    pub(super) cmd: Sender<Cmd>,
    /// `None` once the reactor is shutting down.
    pub(super) wake: Mutex<Option<MultiPtr>>,
}

impl Handle {
    pub(super) fn wake(&self) -> MutexGuard<'_, Option<MultiPtr>> {
        crate::util::lock(&self.wake)
    }

    pub(super) fn post(&self, cmd: Cmd) -> Result<(), NetError> {
        self.cmd
            .send(cmd)
            .map_err(|_| NetError::io("curl reactor stopped"))?;
        if let Some(m) = *self.wake() {
            // SAFETY: the multi is alive while `wake` is Some (under the lock).
            let _ = unsafe { (self.api.multi_wakeup)(m.0.as_ptr()) };
        }
        Ok(())
    }
}

pub(super) enum Cmd {
    Start(TransferBox),
    /// The consumer drained below low water: maybe unpause.
    Flow(usize),
    Cancel(usize),
    WsConnect(Box<Ws>),
    Ws(usize, WsOp),
    /// Socket or pending handshake dropped: close / abort and detach it.
    WsDrop(usize),
    /// The client is gone.
    Shutdown,
}

/// [`BodyControl`] for curl transfers: posts commands to the reactor.
pub(super) struct Control {
    pub(super) id: usize,
    pub(super) handle: Arc<Handle>,
}

impl BodyControl for Control {
    fn set_paused(&self, paused: bool) {
        // Pausing is applied lazily by `write_cb` on the reactor thread.
        if !paused {
            let _ = self.handle.post(Cmd::Flow(self.id));
        }
    }

    fn cancel(&self) {
        let _ = self.handle.post(Cmd::Cancel(self.id));
    }
}

/// Share handles (reactor thread only, no lock callbacks): TLS sessions
/// across easy handles, and in `jar` also the cookie jar. Either may be
/// null (OOM: no sharing).
struct Shares {
    plain: RawShare,
    jar: RawShare,
}

impl Shares {
    fn new(api: &Api, options: &ClientOptions) -> Self {
        let share = |data: &[c_int]| {
            // SAFETY: plain constructor (null on OOM).
            let share = unsafe { (api.share_init)() };
            if !share.is_null() {
                for &d in data {
                    // SAFETY: CURLSHOPT_SHARE reads one `int`.
                    let _ = unsafe { (api.share_setopt)(share, CURLSHOPT_SHARE, d) };
                }
            }
            share
        };
        Self {
            plain: share(&[CURL_LOCK_DATA_SSL_SESSION]),
            jar: if options.use_cookies {
                share(&[CURL_LOCK_DATA_SSL_SESSION, CURL_LOCK_DATA_COOKIE])
            } else {
                ptr::null_mut()
            },
        }
    }

    fn get(&self, jar: Jar) -> RawShare {
        if jar == Jar::Join && !self.jar.is_null() {
            self.jar
        } else {
            self.plain
        }
    }

    fn cleanup(&self, api: &Api) {
        for share in [self.plain, self.jar] {
            if !share.is_null() {
                // SAFETY: no easy references the share any more.
                let _ = unsafe { (api.share_cleanup)(share) };
            }
        }
    }
}

pub(super) struct Reactor {
    api: &'static Api,
    options: Arc<ClientOptions>,
    multi: RawMulti,
    shares: Shares,
    handle: Arc<Handle>,
    http: BTreeMap<usize, TransferBox>,
    ws: BTreeMap<usize, Ws>,
    fds: Vec<WaitFd>,
    /// The client is gone: exit once no transfer or socket is left.
    closing: bool,
}

// SAFETY: the multi / share handles are used by the reactor thread only
// after the move onto it (other threads only call `curl_multi_wakeup`).
unsafe impl Send for Reactor {}

impl Reactor {
    pub(super) fn new(
        api: &'static Api,
        options: Arc<ClientOptions>,
        multi: MultiPtr,
        handle: Arc<Handle>,
    ) -> Self {
        let shares = Shares::new(api, &options);
        Self {
            api,
            options,
            multi: multi.0.as_ptr(),
            shares,
            handle,
            http: BTreeMap::new(),
            ws: BTreeMap::new(),
            fds: Vec::new(),
            closing: false,
        }
    }

    pub(super) fn run(mut self, rx: &Receiver<Cmd>) {
        loop {
            // One turn is one OS callback: wakes batch, a panic ends the
            // reactor (live transfers then fail through dropped senders).
            let backlog = match crate::rtx::os_callback(|| self.turn(rx)) {
                None => return,
                Some(Err((api, rc))) => return self.fail_all(api, rc),
                Some(Ok(backlog)) => backlog,
            };
            if self.finished() {
                return;
            }
            self.fds.clear();
            for ws in self.ws.values() {
                if let WsState::Open(o) = &ws.state
                    && o.want != 0
                {
                    self.fds.push(WaitFd {
                        fd: o.sock,
                        events: o.want,
                        revents: 0,
                    });
                }
            }
            let mut n = 0;
            // SAFETY: `fds` is valid for its length; curl shortens the wait
            // to its own next timeout, senders interrupt it with a wakeup.
            let rc = unsafe {
                (self.api.multi_poll)(
                    self.multi,
                    self.fds.as_mut_ptr(),
                    self.fds.len() as c_uint,
                    if backlog { 0 } else { c_int::MAX },
                    &raw mut n,
                )
            };
            if rc > 0 {
                return self.fail_all("curl_multi_poll", rc);
            }
        }
    }

    /// Commands (`true` = more are waiting), then whatever curl has ready.
    fn turn(&mut self, rx: &Receiver<Cmd>) -> Result<bool, (&'static str, c_int)> {
        let mut backlog = true;
        for _ in 0..COMMANDS_PER_TURN {
            let Ok(cmd) = rx.try_recv() else {
                backlog = false;
                break;
            };
            self.command(cmd);
        }
        if self.finished() {
            return Ok(false);
        }
        let mut running = 0;
        // SAFETY: the multi is owned by this thread.
        let rc = unsafe { (self.api.multi_perform)(self.multi, &raw mut running) };
        if rc > 0 {
            return Err(("curl_multi_perform", rc));
        }
        self.drain_done();
        self.service_ws();
        Ok(backlog)
    }

    /// The multi failed: every transfer and socket fails, once, and the
    /// reactor ends; the client's next request starts a fresh one.
    #[cold]
    fn fail_all(&mut self, api: &'static str, rc: c_int) {
        *self.handle.wake() = None;
        let err = NetError::backend("libcurl", rc.into(), format!("{api} failed"));
        for tb in self.http.values_mut() {
            // SAFETY: reactor thread, outside curl callbacks.
            unsafe { tb.get() }.tx.fail(err.clone());
        }
        for ws in self.ws.values_mut() {
            match &mut ws.state {
                WsState::Open(o) => o.kill(err.clone()),
                WsState::Connecting { reply, .. } => reply.complete(Err(err.clone())),
            }
        }
    }

    fn finished(&self) -> bool {
        self.closing && self.http.is_empty() && self.ws.is_empty()
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Shutdown => self.closing = true,
            Cmd::Start(tb) => self.add(tb),
            Cmd::Flow(id) => self.flow(id),
            Cmd::Cancel(id) => {
                if let Some(mut tb) = self.http.remove(&id) {
                    // SAFETY: outside curl callbacks.
                    self.remove(unsafe { tb.get() }.easy.raw());
                    let _ = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK);
                }
            }
            Cmd::WsConnect(ws) => {
                ws.easy.attach_share(self.shares.get(ws.jar));
                // SAFETY: valid easy + multi.
                let rc = unsafe { (self.api.multi_add)(self.multi, ws.easy.raw()) };
                if rc == 0 {
                    self.ws.insert(ws.id, *ws);
                } else if let WsState::Connecting { reply, .. } = ws.state {
                    reply.complete(Err(NetError::io("curl_multi_add_handle failed")));
                }
            }
            Cmd::Ws(id, op) => match self.ws.get_mut(&id).map(|ws| &mut ws.state) {
                Some(WsState::Open(o)) => o.op(op),
                _ => {
                    if let WsOp::Send(.., reply) = op {
                        reply.complete(Err(NetError::Protocol("websocket not open".into())));
                    }
                }
            },
            Cmd::WsDrop(id) => {
                if let Some(mut ws) = self.ws.remove(&id) {
                    if let WsState::Open(o) = &mut ws.state {
                        // Best-effort close (1000): one flush without blocking.
                        if o.dead.is_none() {
                            o.queue_close(Bytes::copy_from_slice(&1000u16.to_be_bytes()));
                        }
                        if let Some(send) = self.api.ws_send {
                            o.flush(&ws.easy, send);
                        }
                        o.kill(NetError::Cancelled);
                    }
                    self.remove(ws.easy.raw());
                }
            }
        }
    }

    /// The consumer resumed: unpause a transfer `write_cb` paused.
    fn flow(&mut self, id: usize) {
        let Some(tb) = self.http.get_mut(&id) else {
            return;
        };
        // SAFETY: outside curl callbacks; the reference ends before easy_pause.
        let t = unsafe { tb.get() };
        if t.intake == Intake::Open
            || t.tx.is_paused()
            || std::mem::replace(&mut t.intake, Intake::Open) != Intake::Paused
        {
            return;
        }
        let easy = t.easy.raw();
        // SAFETY: may re-enter write_cb, which takes its own reference.
        let rc = unsafe { (self.api.easy_pause)(easy, CURLPAUSE_CONT) };
        // A transfer that cannot resume would stall for good: it ends.
        if rc != CURLE_OK
            && let Some(tb) = self.http.remove(&id)
        {
            self.remove(easy);
            let _ = tb.into_inner().finish(rc);
        }
    }

    /// Put a transfer on the multi.
    fn add(&mut self, mut tb: TransferBox) {
        // SAFETY: not on the multi yet: no callback can alias.
        let t = unsafe { tb.get() };
        // A cancellation posted before Start may already have been consumed.
        if t.tx.is_closed() {
            return;
        }
        t.easy.attach_share(self.shares.get(t.jar));
        let (id, easy) = (t.id, t.easy.raw());
        // SAFETY: valid easy + multi, reactor thread.
        let rc = unsafe { (self.api.multi_add)(self.multi, easy) };
        if rc == 0 {
            self.http.insert(id, tb);
        } else {
            t.tx.fail(NetError::io(format!("curl_multi_add_handle failed ({rc})")));
        }
    }

    /// Start a redirect's next hop under the same id.
    fn follow(&mut self, id: usize, next: NextHop) {
        let NextHop { req, hops, tx } = next;
        let fail = tx.clone();
        match transfer(self.api, &self.options, id, req, hops, tx) {
            Ok(tb) => self.add(tb),
            Err(e) => fail.fail(e),
        }
    }

    fn remove(&self, easy: RawEasy) {
        // SAFETY: the easy was added to this multi; removing twice is harmless.
        let _ = unsafe { (self.api.multi_remove)(self.multi, easy) };
    }

    fn drain_done(&mut self) {
        loop {
            let mut left = 0;
            // SAFETY: reactor thread; the message is valid until the next multi call.
            let msg = unsafe { (self.api.multi_info_read)(self.multi, &raw mut left) };
            // SAFETY: null or a message from curl_multi_info_read.
            let Some(msg) = (unsafe { msg.as_ref() }) else {
                break;
            };
            if msg.msg != CURLMSG_DONE {
                continue;
            }
            // SAFETY: for CURLMSG_DONE `result` is the active member.
            let result = unsafe { msg.data.result };
            let easy = msg.easy_handle;
            let mut id: *mut c_void = ptr::null_mut();
            // SAFETY: CURLINFO_PRIVATE writes one pointer (the stored id).
            let _ = unsafe { (self.api.easy_getinfo)(easy, CURLINFO_PRIVATE, &raw mut id) };
            let id = id as usize;
            if let Some(tb) = self.http.remove(&id) {
                self.remove(easy);
                if let Some(next) = tb.into_inner().finish(result) {
                    self.follow(id, next);
                }
            } else if self
                .ws
                .get(&id)
                .is_some_and(|ws| matches!(ws.state, WsState::Connecting { .. }))
                && let Some(ws) = self.ws.remove(&id)
            {
                // A connect-only easy stays on the multi while its socket is used.
                self.ws_connected(ws, result);
            }
        }
    }

    fn ws_connected(&mut self, ws: Ws, result: CurlCode) {
        let Ws {
            easy,
            id,
            jar,
            state,
        } = ws;
        let WsState::Connecting {
            headers,
            reply,
            handle,
            max_message,
        } = state
        else {
            return;
        };
        if !headers.raw.is_null() {
            // SAFETY: null clears the option, so curl keeps no pointer into
            // the list freed next.
            let _ = unsafe { easy.ptr(CURLOPT_HTTPHEADER, ptr::null()) };
        }
        drop(headers);
        let code = easy.info_long(CURLINFO_RESPONSE_CODE);
        let outcome = if result != CURLE_OK {
            Err(map_code(
                result,
                self.api.strerror(result),
                easy.info_long(CURLINFO_OS_ERRNO),
                easy.timeout_phase(),
            ))
        } else if code != 101 {
            Err(NetError::Protocol(format!(
                "websocket upgrade failed: HTTP {code}"
            )))
        } else {
            easy.active_socket()
                .ok_or_else(|| NetError::io("websocket: no active socket"))
        };
        match outcome {
            Ok(sock) => {
                let inbox = Arc::new(Inbox::default());
                let open = WsOpen::new(sock, max_message, Arc::clone(&inbox));
                self.ws.insert(
                    id,
                    Ws {
                        easy,
                        id,
                        jar,
                        state: WsState::Open(Box::new(open)),
                    },
                );
                reply.complete(Ok(CurlWs { id, handle, inbox }));
            }
            Err(e) => {
                self.remove(easy.raw());
                reply.complete(Err(e));
            }
        }
    }

    fn service_ws(&mut self) {
        let (Some(send), Some(recv)) = (self.api.ws_send, self.api.ws_recv) else {
            return;
        };
        for ws in self.ws.values_mut() {
            // A failed socket still flushes its queued close.
            if let WsState::Open(o) = &mut ws.state
                && (o.dead.is_none() || o.has_queued())
            {
                o.service(&ws.easy, send, recv);
            }
        }
    }
}

/// The reactor owns the multi and the shares: freed when it ends (also
/// when its thread never started).
impl Drop for Reactor {
    fn drop(&mut self) {
        *self.handle.wake() = None;
        for (_, mut tb) in std::mem::take(&mut self.http) {
            // SAFETY: the sole owner, outside callbacks.
            let easy = unsafe { tb.get() }.easy.raw();
            self.remove(easy);
            if let Some(next) = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK) {
                next.tx.fail(NetError::Cancelled);
            }
        }
        for (_, mut ws) in std::mem::take(&mut self.ws) {
            self.remove(ws.easy.raw());
            if let WsState::Open(o) = &mut ws.state {
                o.kill(NetError::Cancelled);
            }
        }
        // SAFETY: every easy is removed; the multi is owned by this thread.
        let _ = unsafe { (self.api.multi_cleanup)(self.multi) };
        self.shares.cleanup(self.api);
    }
}
