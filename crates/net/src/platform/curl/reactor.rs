//! The reactor thread: owns the curl multi, its easy handles and the
//! share handles. Other threads leave a [`Cmd`] in the [`Handle`]'s mailbox
//! (one lock; only the first command of a batch pays for a
//! `curl_multi_wakeup`); the reactor sleeps in `curl_multi_poll` until
//! curl's timer, a socket event or a wakeup. Upgraded `WebSockets`
//! ([`super::ws`]) are polled as extra descriptors.

use std::ffi::{c_int, c_long, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use super::ffi::{
    Api, CURL_LOCK_DATA_COOKIE, CURL_LOCK_DATA_SSL_SESSION, CURLE_ABORTED_BY_CALLBACK, CURLE_OK,
    CURLINFO_PRIVATE, CURLMOPT_MAX_HOST_CONNECTIONS, CURLMSG_DONE, CURLPAUSE_CONT, CURLSHOPT_SHARE,
    Easy, RawEasy, RawMulti, RawShare,
};
use super::transfer::{Intake, NextHop, TransferBox, transfer};
#[cfg(feature = "ws")]
use super::ws::{Sockets, WsCmd};
use crate::error::NetError;
use crate::exchange::BodyControl;
use crate::options::ClientOptions;
use crate::util::{Table, lock};

/// Commands waiting for the reactor, and the multi to wake it through.
struct Mailbox {
    multi: NonNull<c_void>,
    cmds: Vec<Cmd>,
}

// SAFETY: other threads call only `curl_multi_wakeup` through `multi`, which
// libcurl documents as thread-safe; the mailbox is emptied (under its lock)
// before `curl_multi_cleanup`. `Cmd` is `Send`.
unsafe impl Send for Mailbox where Cmd: Send {}

/// Cross-thread handle to a running reactor.
pub(super) struct Handle {
    api: &'static Api,
    /// `None` once the reactor is ending: it takes nothing more.
    mail: Mutex<Option<Mailbox>>,
}

impl Handle {
    pub(super) fn running(&self) -> bool {
        lock(&self.mail).is_some()
    }

    pub(super) fn post(&self, cmd: Cmd) -> Result<(), NetError> {
        let mut mail = lock(&self.mail);
        let Some(m) = mail.as_mut() else {
            drop(mail); // `cmd` is dropped after the lock: that runs wakers
            return Err(NetError::io("curl reactor stopped"));
        };
        m.cmds.push(cmd);
        // The reactor empties the box every turn before it sleeps, so a
        // non-empty one already has its wakeup.
        if m.cmds.len() == 1 {
            // SAFETY: the multi is alive while the mailbox is (under the lock).
            let _ = unsafe { (self.api.multi_wakeup)(m.multi.as_ptr()) };
        }
        Ok(())
    }

    /// Swap the waiting commands for the (empty) `cmds`.
    fn take(&self, cmds: &mut Vec<Cmd>) {
        if let Some(m) = lock(&self.mail).as_mut() {
            std::mem::swap(&mut m.cmds, cmds);
        }
    }

    /// Refuse commands from now on; those still waiting are dropped, which
    /// fails their consumers (outside the lock).
    fn close(&self) {
        let mail = lock(&self.mail).take();
        drop(mail);
    }
}

pub(super) enum Cmd {
    Start(TransferBox),
    /// The consumer drained below low water: maybe unpause.
    Flow(usize),
    Cancel(usize),
    #[cfg(feature = "ws")]
    Ws(WsCmd),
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

/// The curl multi and its share handles, used by the reactor thread only.
/// The shares (no lock callbacks) carry TLS sessions across easy handles,
/// and `jar` also the cookie jar; either may be null (OOM: no sharing).
pub(super) struct Multi {
    pub(super) api: &'static Api,
    raw: RawMulti,
    plain: RawShare,
    jar: RawShare,
}

impl Multi {
    fn new(
        api: &'static Api,
        options: &ClientOptions,
    ) -> Result<(Self, NonNull<c_void>), NetError> {
        // SAFETY: plain constructor.
        let raw = unsafe { (api.multi_init)() };
        let raw = NonNull::new(raw).ok_or_else(|| NetError::io("curl_multi_init failed"))?;
        if let Some(n) = options.max_connections_per_host {
            let n = c_long::try_from(n.get()).unwrap_or(c_long::MAX);
            // SAFETY: CURLMOPT_MAX_HOST_CONNECTIONS takes a `long`.
            let _ = unsafe { (api.multi_setopt)(raw.as_ptr(), CURLMOPT_MAX_HOST_CONNECTIONS, n) };
        }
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
        let multi = Self {
            api,
            raw: raw.as_ptr(),
            plain: share(&[CURL_LOCK_DATA_SSL_SESSION]),
            jar: if options.use_cookies {
                share(&[CURL_LOCK_DATA_SSL_SESSION, CURL_LOCK_DATA_COOKIE])
            } else {
                ptr::null_mut()
            },
        };
        Ok((multi, raw))
    }

    /// Start driving `easy`, joined to its share.
    pub(super) fn add(&self, easy: &Easy, use_cookies: bool) -> Result<(), NetError> {
        easy.attach_share(if use_cookies && !self.jar.is_null() {
            self.jar
        } else {
            self.plain
        });
        // SAFETY: valid easy + multi, reactor thread.
        match unsafe { (self.api.multi_add)(self.raw, easy.raw()) } {
            0 => Ok(()),
            rc => Err(NetError::io(format!("curl_multi_add_handle failed ({rc})"))),
        }
    }

    pub(super) fn remove(&self, easy: RawEasy) {
        // SAFETY: the easy was added to this multi; removing twice is harmless.
        let _ = unsafe { (self.api.multi_remove)(self.raw, easy) };
    }
}

impl Drop for Multi {
    fn drop(&mut self) {
        // SAFETY: every easy is removed; the multi is owned by this thread.
        let _ = unsafe { (self.api.multi_cleanup)(self.raw) };
        for share in [self.plain, self.jar] {
            if !share.is_null() {
                // SAFETY: no easy references the share any more.
                let _ = unsafe { (self.api.share_cleanup)(share) };
            }
        }
    }
}

pub(super) struct Reactor {
    options: Arc<ClientOptions>,
    handle: Arc<Handle>,
    http: Table<TransferBox>,
    #[cfg(feature = "ws")]
    ws: Sockets,
    /// The batch being applied (kept for its capacity).
    cmds: Vec<Cmd>,
    /// The client is gone: exit once no transfer or socket is left.
    closing: bool,
    /// Last field: freed after every easy above.
    multi: Multi,
}

// SAFETY: the multi / share handles are used by the reactor thread only
// after the move onto it (other threads only call `curl_multi_wakeup`).
unsafe impl Send for Reactor {}

impl Reactor {
    /// A reactor ready to [`run`](Self::run) on its thread, and its handle.
    pub(super) fn new(
        api: &'static Api,
        options: Arc<ClientOptions>,
    ) -> Result<(Self, Arc<Handle>), NetError> {
        let (multi, raw) = Multi::new(api, &options)?;
        let handle = Arc::new(Handle {
            api,
            mail: Mutex::new(Some(Mailbox {
                multi: raw,
                cmds: Vec::new(),
            })),
        });
        let reactor = Self {
            options,
            handle: Arc::clone(&handle),
            http: Table::default(),
            #[cfg(feature = "ws")]
            ws: Sockets::default(),
            cmds: Vec::new(),
            closing: false,
            multi,
        };
        Ok((reactor, handle))
    }

    pub(super) fn run(mut self) {
        // One turn is one OS callback: wakes batch, a panic ends the
        // reactor (live transfers then fail through dropped senders).
        while let Some(turn) = crate::rtx::os_callback(|| self.turn()) {
            let polled = turn.and_then(|()| {
                if self.finished() {
                    return Ok(false);
                }
                self.poll().map(|()| true)
            });
            match polled {
                Ok(true) => {}
                Ok(false) => return,
                Err((api, rc)) => return self.fail_all(api, rc),
            }
        }
    }

    /// Sleep until curl or a command needs a turn.
    fn poll(&mut self) -> Result<(), (&'static str, c_int)> {
        #[cfg(feature = "ws")]
        let fds = self.ws.fds();
        #[cfg(not(feature = "ws"))]
        let fds = &mut [];
        let mut n = 0;
        // SAFETY: `fds` is valid for its length; curl shortens the wait
        // to its own next timeout, senders interrupt it with a wakeup.
        let rc = unsafe {
            (self.multi.api.multi_poll)(
                self.multi.raw,
                fds.as_mut_ptr(),
                fds.len() as c_uint,
                c_int::MAX,
                &raw mut n,
            )
        };
        if rc > 0 {
            return Err(("curl_multi_poll", rc));
        }
        Ok(())
    }

    /// The commands posted so far, then whatever curl has ready.
    fn turn(&mut self) -> Result<(), (&'static str, c_int)> {
        let mut cmds = std::mem::take(&mut self.cmds);
        self.handle.take(&mut cmds);
        for cmd in cmds.drain(..) {
            self.command(cmd);
        }
        self.cmds = cmds;
        if self.finished() {
            return Ok(());
        }
        let mut running = 0;
        // SAFETY: the multi is owned by this thread.
        let rc = unsafe { (self.multi.api.multi_perform)(self.multi.raw, &raw mut running) };
        if rc > 0 {
            return Err(("curl_multi_perform", rc));
        }
        self.drain_done();
        #[cfg(feature = "ws")]
        self.ws.service(self.multi.api);
        Ok(())
    }

    /// The multi failed: every transfer and socket fails, once, and the
    /// reactor ends; the client's next request starts a fresh one.
    #[cold]
    fn fail_all(&mut self, api: &'static str, rc: c_int) {
        self.handle.close();
        let err = NetError::backend("libcurl", rc.into(), format!("{api} failed"));
        for tb in self.http.values_mut() {
            // SAFETY: reactor thread, outside curl callbacks.
            unsafe { tb.get() }.tx.fail(err.clone());
        }
        #[cfg(feature = "ws")]
        self.ws.fail_all(&err);
    }

    fn finished(&self) -> bool {
        #[cfg(feature = "ws")]
        if !self.ws.is_empty() {
            return false;
        }
        self.closing && self.http.is_empty()
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Shutdown => self.closing = true,
            Cmd::Start(tb) => self.add(tb),
            Cmd::Flow(id) => self.flow(id),
            Cmd::Cancel(id) => {
                if let Some(mut tb) = self.http.remove(id) {
                    // SAFETY: outside curl callbacks.
                    self.multi.remove(unsafe { tb.get() }.easy.raw());
                    let _ = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK);
                }
            }
            #[cfg(feature = "ws")]
            Cmd::Ws(cmd) => self.ws.command(&self.multi, cmd),
        }
    }

    /// The consumer resumed: unpause a transfer `write_cb` paused.
    fn flow(&mut self, id: usize) {
        let Some(tb) = self.http.get_mut(id) else {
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
        let rc = unsafe { (self.multi.api.easy_pause)(easy, CURLPAUSE_CONT) };
        // A transfer that cannot resume would stall for good: it ends.
        if rc != CURLE_OK
            && let Some(tb) = self.http.remove(id)
        {
            self.multi.remove(easy);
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
        match self.multi.add(&t.easy, t.req.use_cookies) {
            Ok(()) => {
                let id = t.id;
                self.http.insert(id, tb);
            }
            Err(e) => t.tx.fail(e),
        }
    }

    /// Start a redirect's next hop under the same id.
    fn follow(&mut self, id: usize, next: NextHop) {
        let NextHop { req, hops, tx } = next;
        let fail = tx.clone();
        match transfer(self.multi.api, &self.options, id, req, hops, tx) {
            Ok(tb) => self.add(tb),
            Err(e) => fail.fail(e),
        }
    }

    fn drain_done(&mut self) {
        loop {
            let mut left = 0;
            // SAFETY: reactor thread; the message is valid until the next multi call.
            let msg = unsafe { (self.multi.api.multi_info_read)(self.multi.raw, &raw mut left) };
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
            let _ = unsafe { (self.multi.api.easy_getinfo)(easy, CURLINFO_PRIVATE, &raw mut id) };
            let id = id as usize;
            #[cfg(feature = "ws")]
            self.ws.connected(&self.multi, id, result);
            if let Some(tb) = self.http.remove(id) {
                self.multi.remove(easy);
                if let Some(next) = tb.into_inner().finish(result) {
                    self.follow(id, next);
                }
            }
        }
    }
}

/// The reactor owns every easy: off the multi before it is freed (also
/// when its thread never started).
impl Drop for Reactor {
    fn drop(&mut self) {
        self.handle.close();
        for mut tb in std::mem::take(&mut self.http) {
            // SAFETY: the sole owner, outside callbacks.
            self.multi.remove(unsafe { tb.get() }.easy.raw());
            if let Some(next) = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK) {
                next.tx.fail(NetError::Cancelled);
            }
        }
        #[cfg(feature = "ws")]
        self.ws.close_all(&self.multi);
    }
}
