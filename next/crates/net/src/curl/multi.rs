//! The engine: one libcurl multi handle served by the process epoll set.
//!
//! libcurl's multi *socket* API has curl tell us which sockets it waits on and when it next
//! wants a call; we wait on them with one [`Wait`] per socket and one [`Timer`], and answer
//! with `curl_multi_socket_action`. Those `rt` callbacks run inside `Driver::dispatch`, one
//! at a time, on whichever thread drives the set (the CLI's `block_on`, an embedder's loop).
//! There is no thread of ours: libcurl's threaded resolver is the only other one.
//!
//! # Who touches the multi
//!
//! libcurl's multi is not thread-safe, and a request can start, cancel or resume on any
//! thread. So no thread but the dispatcher calls it: [`Engine::submit`] queues a [`Cmd`] and
//! rings the `bell` (an immediate timer), and the next dispatched callback applies the
//! queue before it serves curl. The [`Core`] mutex around the multi is therefore never
//! contended; it exists to make the sharing safe, and no curl callback re-enters it.
//! Dropping a `Wait` inside a callback is the rt contract (unregistered at once, freed
//! after the batch), which is what the socket callback does when curl removes a socket.
//! Were a foreign thread to call the multi, that same drop would fence on a dispatch batch
//! that waits for the mutex.
//!
//! An engine lives while a transfer (its control closure) or a WebSocket holds it; the
//! callbacks hold it weakly, so an idle engine goes with its client.

use std::{
    collections::HashMap,
    ffi::{c_int, c_long, c_void},
    io, mem,
    os::fd::BorrowedFd,
    ptr::NonNull,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use rt::{Interest, Qos, Timer, Wait};

use super::{
    sym::{Api, CurlMsg, RawEasy, RawShare, Socket},
    transfer::{CURLINFO_PRIVATE, CURLPAUSE_CONT, TransferBox},
    ws,
};
use crate::{Code, Error, Kind};

const CURL_POLL_IN: c_int = 1;
const CURL_POLL_OUT: c_int = 2;
const CURL_POLL_INOUT: c_int = 3;
const CURL_CSELECT_IN: c_int = 1;
const CURL_CSELECT_OUT: c_int = 2;
const CURL_CSELECT_ERR: c_int = 4;
const CURL_SOCKET_TIMEOUT: Socket = -1;
const CURLMSG_DONE: c_int = 1;
const CURLMOPT_SOCKETDATA: c_int = 10002;
const CURLMOPT_TIMERDATA: c_int = 10005;
/// `CURL_LOCK_DATA_SSL_SESSION`: transfers share TLS sessions (one multi already shares
/// connections and DNS).
const CURL_LOCK_DATA_SSL_SESSION: c_int = 4;

/// What the dispatcher is asked to do, from any thread.
pub(super) enum Cmd {
    /// Put a request on the multi.
    Start(TransferBox),
    /// Put a WebSocket upgrade on the multi.
    Open(Box<ws::Conn>),
    /// The consumer is gone: end the transfer or close the socket.
    Cancel(usize),
    /// The consumer drained its queue: read on.
    Resume(usize),
    /// The request body has bytes after a pending poll: send on.
    Unpause(usize),
    /// A WebSocket has frames to send or room to receive.
    Poke(usize),
}

/// What woke the dispatcher.
#[derive(Clone, Copy, Debug)]
pub(super) enum Event {
    /// curl's timer, or the bell (queued commands): `CURL_SOCKET_TIMEOUT`.
    Timeout,
    /// A socket curl waits on is ready, in `CURL_CSELECT_*` terms.
    Socket(Socket, c_int),
    /// The socket of the WebSocket with this id is ready.
    Ws(usize),
}

/// The two timers: curl's own deadline, and the bell the other threads ring.
struct Clocks {
    timer: Timer,
    bell: Timer,
}

/// The sockets curl waits on.
#[derive(Default)]
struct Sockets {
    waits: HashMap<Socket, (Interest, Wait<BorrowedFd<'static>>)>,
    /// Sockets whose wait could not be registered or re-armed: curl is told they failed.
    failed: Vec<Socket>,
}

pub(super) struct Engine {
    pub(super) api: &'static Api,
    me: Weak<Engine>,
    qos: Qos,
    ids: AtomicUsize,
    core: Mutex<Core>,
    sockets: Mutex<Sockets>,
    cmds: Mutex<Vec<Cmd>>,
    clocks: OnceLock<Clocks>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An `rt` timer refused: `Unsupported` where nobody drives the epoll set.
fn timer_error(error: &io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::Unsupported => Error::new(Kind::Unsupported, "timer"),
        _ => {
            let code = error.raw_os_error().map_or(Code::None, Code::Os);
            Error::new(Kind::Io, "timer").with_code(code)
        }
    }
}

impl Engine {
    /// A multi handle with its two timers. Needs a driven epoll set (the timers' creation).
    ///
    /// # Errors
    ///
    /// `Unsupported` ("timer") where nobody drives the set; `Io` when curl or the OS refuses.
    pub(super) fn new(api: &'static Api, qos: Qos) -> Result<Arc<Self>, Error> {
        // SAFETY: a plain constructor; null means out of memory.
        let multi = unsafe { api.multi_init() };
        let multi = NonNull::new(multi).ok_or(Error::new(Kind::Io, "curl_multi_init"))?;
        // SAFETY: a plain constructor; null (no sharing) is fine.
        let share = unsafe { api.share_init() };
        if !share.is_null() {
            // SAFETY: a live share; the option reads one `int`.
            let _ = unsafe { api.share_data(share, CURL_LOCK_DATA_SSL_SESSION) };
        }
        let engine = Arc::new_cyclic(|me| Engine {
            api,
            me: me.clone(),
            qos,
            ids: AtomicUsize::new(1),
            core: Mutex::new(Core {
                api,
                multi,
                share,
                transfers: HashMap::new(),
                conns: HashMap::new(),
            }),
            sockets: Mutex::new(Sockets::default()),
            cmds: Mutex::new(Vec::new()),
            clocks: OnceLock::new(),
        });
        let clock = || {
            let me = Arc::downgrade(&engine);
            Timer::new(qos, move || {
                if let Some(engine) = me.upgrade() {
                    engine.turn(Event::Timeout);
                }
            })
            .map_err(|e| timer_error(&e))
        };
        let clocks = Clocks {
            timer: clock()?,
            bell: clock()?,
        };
        let _ = engine.clocks.set(clocks);
        let userp = Arc::as_ptr(&engine).cast::<c_void>();
        // SAFETY: a live multi; the engine outlives it (its `Drop` cleans the multi up) and
        // is the callbacks' only user data; the callbacks have the documented prototypes.
        unsafe { api.multi_socket_cb(multi.as_ptr(), socket_cb) };
        // SAFETY: as above.
        unsafe { api.multi_ptr(multi.as_ptr(), CURLMOPT_SOCKETDATA, userp) };
        // SAFETY: as above.
        unsafe { api.multi_timer_cb(multi.as_ptr(), timer_cb) };
        // SAFETY: as above.
        unsafe { api.multi_ptr(multi.as_ptr(), CURLMOPT_TIMERDATA, userp) };
        Ok(engine)
    }

    pub(super) fn next_id(&self) -> usize {
        self.ids.fetch_add(1, Ordering::Relaxed)
    }

    /// This engine as a strong reference (the engine is alive, so it exists).
    pub(super) fn strong(&self) -> Result<Arc<Engine>, Error> {
        self.me
            .upgrade()
            .ok_or(Error::new(Kind::Cancelled, "engine"))
    }

    /// Queues `cmd` for the dispatcher and rings the bell if it was idle. Any thread.
    pub(super) fn submit(&self, cmd: Cmd) {
        let first = {
            let mut cmds = lock(&self.cmds);
            cmds.push(cmd);
            cmds.len() == 1
        };
        if first && let Some(clocks) = self.clocks.get() {
            clocks.bell.set(Instant::now());
        }
    }

    /// A wait on `fd` for the dispatcher to answer with `event`.
    pub(super) fn wait_on(
        &self,
        fd: Socket,
        interest: Interest,
        event: Event,
    ) -> io::Result<Wait<BorrowedFd<'static>>> {
        // SAFETY: the connection's socket stays open until curl is told to remove it
        // (`watch`) or its easy handle is cleaned up, and the wait is dropped first.
        let socket = unsafe { BorrowedFd::borrow_raw(fd) };
        let me = self.me.clone();
        Wait::new(socket, interest, self.qos, move || {
            if let Some(engine) = me.upgrade() {
                engine.turn(event);
            }
        })
    }

    /// Hands curl's socket over to the owner of a WebSocket (its wait replaces curl's).
    pub(super) fn release(&self, fd: Socket) {
        lock(&self.sockets).waits.remove(&fd);
    }

    /// One dispatched callback: apply the queued commands, then serve curl.
    fn turn(&self, event: Event) {
        let mut core = lock(&self.core);
        for cmd in mem::take(&mut *lock(&self.cmds)) {
            core.apply(self, cmd);
        }
        match event {
            Event::Timeout => core.action(CURL_SOCKET_TIMEOUT, 0),
            Event::Socket(fd, events) => {
                core.action(fd, events);
                self.rearm(fd);
            }
            Event::Ws(id) => core.service(self, id),
        }
        core.settle(self);
    }

    /// The wait is one-shot: arm it again for the interest curl still has in `fd`.
    fn rearm(&self, fd: Socket) {
        let mut sockets = lock(&self.sockets);
        if let Some((_, wait)) = sockets.waits.get(&fd)
            && wait.arm().is_err()
        {
            sockets.waits.remove(&fd);
            sockets.failed.push(fd);
        }
    }

    /// curl's socket callback: it now wants `what` of `fd`, or is done with it.
    fn watch(&self, fd: Socket, what: c_int) {
        let interest = match what {
            CURL_POLL_IN => Interest::Read,
            CURL_POLL_OUT => Interest::Write,
            CURL_POLL_INOUT => Interest::ReadWrite,
            _ => {
                // Before curl closes it: the registration must not outlive the fd.
                lock(&self.sockets).waits.remove(&fd);
                return;
            }
        };
        let mut sockets = lock(&self.sockets);
        let armed = match sockets.waits.get(&fd) {
            Some((have, wait)) if *have == interest => wait.arm(),
            _ => {
                // epoll holds an fd once: the old registration goes first.
                sockets.waits.remove(&fd);
                let events = match interest {
                    Interest::Read => CURL_CSELECT_IN,
                    Interest::Write => CURL_CSELECT_OUT,
                    Interest::ReadWrite => CURL_CSELECT_IN | CURL_CSELECT_OUT,
                };
                self.wait_on(fd, interest, Event::Socket(fd, events))
                    .and_then(|wait| {
                        wait.arm()?;
                        sockets.waits.insert(fd, (interest, wait));
                        Ok(())
                    })
            }
        };
        if armed.is_err() {
            sockets.waits.remove(&fd);
            sockets.failed.push(fd);
        }
    }

    /// curl's timer callback: call back in `ms` milliseconds (0: as soon as possible, but
    /// not from here), or never for a negative value.
    fn arm_timer(&self, ms: c_long) {
        let Some(clocks) = self.clocks.get() else {
            return;
        };
        let at = u64::try_from(ms)
            .ok()
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
        match at {
            Some(at) => clocks.timer.set(at),
            None => clocks.timer.cancel(),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // No callback can run: they hold the engine while they do. The multi's socket
        // callbacks, called while it is cleaned up, find the rest of the engine intact.
        self.core
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .teardown();
    }
}

/// # Safety
///
/// curl callback: `userp` is the `Engine` registered as `SOCKETDATA`.
unsafe extern "C" fn socket_cb(
    _easy: RawEasy,
    fd: Socket,
    what: c_int,
    userp: *mut c_void,
    _socketp: *mut c_void,
) -> c_int {
    // SAFETY: curl calls this only inside calls the engine makes while it is alive.
    let engine = unsafe { &*userp.cast::<Engine>() };
    engine.watch(fd, what);
    0
}

/// # Safety
///
/// curl callback: `userp` is the `Engine` registered as `TIMERDATA`.
unsafe extern "C" fn timer_cb(_multi: *mut c_void, ms: c_long, userp: *mut c_void) -> c_int {
    // SAFETY: as in `socket_cb`.
    let engine = unsafe { &*userp.cast::<Engine>() };
    engine.arm_timer(ms);
    0
}

/// The multi handle and what is on it. Only the dispatcher uses it (see the module docs).
struct Core {
    api: &'static Api,
    multi: NonNull<c_void>,
    share: RawShare,
    transfers: HashMap<usize, TransferBox>,
    conns: HashMap<usize, ws::Conn>,
}

// SAFETY: the raw handles are used by one thread at a time (the dispatcher, under the
// engine's mutex).
unsafe impl Send for Core {}

impl Core {
    fn apply(&mut self, engine: &Engine, cmd: Cmd) {
        match cmd {
            Cmd::Start(mut tb) => {
                // SAFETY: on no multi yet: no callback can run.
                let t = unsafe { tb.get() };
                let (id, easy) = (t.id(), t.easy().raw());
                t.easy().attach(self.share);
                match self.add(easy) {
                    Ok(()) => {
                        self.transfers.insert(id, tb);
                    }
                    Err(error) => tb.into_inner().fail(error),
                }
            }
            Cmd::Open(conn) => {
                conn.easy().attach(self.share);
                match self.add(conn.easy().raw()) {
                    Ok(()) => {
                        self.conns.insert(conn.id(), *conn);
                    }
                    Err(error) => conn.fail(error),
                }
            }
            Cmd::Cancel(id) => {
                if let Some(mut tb) = self.transfers.remove(&id) {
                    // SAFETY: outside curl calls.
                    self.detach(unsafe { tb.get() }.easy().raw());
                } else if let Some(mut conn) = self.conns.remove(&id) {
                    conn.close(engine);
                    self.detach(conn.easy().raw());
                }
            }
            Cmd::Resume(id) => {
                if let Some(tb) = self.transfers.get_mut(&id) {
                    // SAFETY: outside curl calls.
                    unsafe { tb.get() }.resume();
                }
                self.unpause(id);
            }
            Cmd::Unpause(id) => self.unpause(id),
            Cmd::Poke(id) => self.service(engine, id),
        }
    }

    fn add(&self, easy: RawEasy) -> Result<(), Error> {
        // SAFETY: a live easy handle and multi, used by the dispatcher.
        let rc = unsafe { self.api.multi_add_handle(self.multi.as_ptr(), easy) };
        if rc == 0 {
            Ok(())
        } else {
            Err(Error::new(Kind::Io, "curl_multi_add_handle").with_code(Code::Curl(rc)))
        }
    }

    fn detach(&self, easy: RawEasy) {
        // SAFETY: a live easy handle and multi; removing a handle twice is harmless.
        let _ = unsafe { self.api.multi_remove_handle(self.multi.as_ptr(), easy) };
    }

    /// Continues a transfer curl paused (a refused delivery, or a pending request body).
    fn unpause(&mut self, id: usize) {
        let Some(tb) = self.transfers.get_mut(&id) else {
            return;
        };
        // SAFETY: outside curl calls; the reference ends before `easy_pause`, which may run
        // the write callback and its own reference.
        let easy = unsafe { tb.get() }.easy().raw();
        // SAFETY: a live easy handle on this multi.
        let rc = unsafe { self.api.easy_pause(easy, CURLPAUSE_CONT) };
        if rc != 0 {
            // A transfer that cannot resume would stall for good: it ends.
            self.end(id, rc);
        }
    }

    /// Takes a finished transfer off the multi and delivers its outcome.
    fn end(&mut self, id: usize, result: c_int) {
        if let Some(mut tb) = self.transfers.remove(&id) {
            // SAFETY: outside curl calls.
            self.detach(unsafe { tb.get() }.easy().raw());
            tb.into_inner().finish(result);
        }
    }

    fn service(&mut self, engine: &Engine, id: usize) {
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.service(engine);
        }
    }

    /// `curl_multi_socket_action`: curl does what `fd` being ready (or its timeout) allows.
    fn action(&mut self, fd: Socket, events: c_int) {
        let mut running = 0;
        // SAFETY: a live multi, used by the dispatcher.
        let rc = unsafe {
            self.api
                .multi_socket_action(self.multi.as_ptr(), fd, events, &raw mut running)
        };
        if rc > 0 {
            self.fail_all(rc);
        }
    }

    /// The multi itself failed: its state is not to be trusted, so everything on it fails
    /// with that error, once. (The next request still works: the multi is reused.)
    #[cold]
    fn fail_all(&mut self, rc: c_int) {
        let error = Error::new(Kind::Io, "curl_multi_socket_action").with_code(Code::Curl(rc));
        for (_, mut tb) in mem::take(&mut self.transfers) {
            // SAFETY: outside curl calls.
            self.detach(unsafe { tb.get() }.easy().raw());
            tb.into_inner().fail(error);
        }
        for (_, conn) in mem::take(&mut self.conns) {
            self.detach(conn.easy().raw());
            conn.fail(error);
        }
    }

    /// After an action: tell curl about sockets that could not be waited on, then deliver
    /// every finished transfer.
    fn settle(&mut self, engine: &Engine) {
        loop {
            let failed = lock(&engine.sockets).failed.pop();
            let Some(fd) = failed else { break };
            self.action(fd, CURL_CSELECT_ERR);
        }
        loop {
            let mut left = 0;
            // SAFETY: a live multi, used by the dispatcher.
            let msg = unsafe { self.api.multi_info_read(self.multi.as_ptr(), &raw mut left) };
            // SAFETY: a non-null message stays valid until the next call on the multi.
            let Some(CurlMsg {
                msg,
                easy_handle,
                data,
            }) = (unsafe { msg.as_ref() })
            else {
                return;
            };
            if *msg != CURLMSG_DONE {
                continue;
            }
            // SAFETY: for `CURLMSG_DONE` the `result` member is the active one.
            let result = unsafe { data.result };
            // SAFETY: a live easy handle; `PRIVATE` yields the id we stored.
            let id = unsafe { self.api.info_ptr(*easy_handle, CURLINFO_PRIVATE) } as usize;
            if self.transfers.contains_key(&id) {
                self.end(id, result);
            } else if let Some(conn) = self.conns.get_mut(&id)
                && let Err(error) = conn.opened(engine, result)
                && let Some(conn) = self.conns.remove(&id)
            {
                self.detach(conn.easy().raw());
                conn.fail(error);
            }
        }
    }

    /// The engine is going: nothing on the multi survives it.
    fn teardown(&mut self) {
        for (_, mut tb) in mem::take(&mut self.transfers) {
            // SAFETY: nothing else runs.
            self.detach(unsafe { tb.get() }.easy().raw());
        }
        for (_, conn) in mem::take(&mut self.conns) {
            self.detach(conn.easy().raw());
        }
        // SAFETY: every easy handle is off the multi, which this thread alone uses.
        let _ = unsafe { self.api.multi_cleanup(self.multi.as_ptr()) };
        if !self.share.is_null() {
            // SAFETY: no easy handle references the share any more.
            let _ = unsafe { self.api.share_cleanup(self.share) };
        }
    }
}
