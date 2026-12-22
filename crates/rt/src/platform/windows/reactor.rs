//! Socket readiness via `ProcessSocketNotifications` (Windows 11 / Server 2022+).
//!
//! Each [`OsIo`] is a level-triggered, one-shot registration on one process
//! IOCP: every notification disables it, so the draining thread reports both
//! directions disarmed and core re-enables only what a poll still waits for
//! (enabling an already-ready socket queues a completion at once, so nothing
//! is missed).
//!
//! Drainers: the port's own waiters (`rt-iocp` threads) dequeue completions
//! in batches, mark readiness, queue the woken tasks on their runtimes'
//! async lanes, and run the first one themselves as a worker turn
//! ([`runtime::run_first`]). A readiness wake then reaches its task through
//! one thread wake, of a thread blocked in the kernel on the port, instead of
//! a second hop to a Thread Pool worker, which the pool releases without the
//! wake boost and which waits out a quantum while other processes keep every
//! core busy (`tpool.rs`). Liveness: a drainer runs a task only while
//! another one is waiting on the port ([`Drainers`]), so a task that blocks
//! or computes for long never leaves completions undequeued; without a spare
//! waiter the task goes to the lane as before and a spare starts. The
//! port's concurrency value is the CPU count, and at most all but one
//! drainer run tasks, so the kernel always releases the waiting one. Tasks
//! of `Utility` / `Background` (and elevated) runtimes always go to their
//! lane, whose threads carry the class. Drainers are not counted against a
//! runtime's worker ceiling (a `block_on` thread is not either).
//!
//! Idle: one drainer waits forever. A spare waits at most [`IDLE`] at a time
//! and exits at a timeout unless some drainer ran a task since the last
//! spare timeout (`Drainers::needed`), so steady traffic keeps it and an idle
//! process returns to one blocked thread with no periodic wakeup.
//!
//! The completion key is a token into a generation [`Slab`]: with several
//! drainers, one may still hold a dequeued notification for a registration
//! whose final `REMOVE` another just dequeued (see `slab.rs`).
//!
//! Ownership: the registration owns its socket ([`OwnedSocket`]), so a socket
//! has exactly one registration by construction. `SOCK_NOTIFY_REGISTRATION`
//! requires the handle to stay open until the final `REMOVE` is dequeued, so
//! the socket lives in the completion key: dropping the registration only
//! requests the removal (it never blocks, so it is safe on the drain thread
//! itself, e.g. a closed runtime cancelling a woken task inline), and the
//! socket closes with the key's last count, never before the drain thread
//! has dequeued that `REMOVE` and released the port's lease.
//!
//! Limits: sockets only. `ProcessSocketNotifications` needs
//! Windows 11 / Windows Server 2022 (build 20348) or later; on older builds
//! registration returns `ErrorKind::Unsupported` (the API is resolved at
//! runtime, so the binary still loads on Windows 10).

use std::io;
use std::os::windows::io::{
    AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle, OwnedSocket, RawSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Networking::WinSock::{
    SOCK_NOTIFY_EVENT_ERR, SOCK_NOTIFY_EVENT_HANGUP, SOCK_NOTIFY_EVENT_IN, SOCK_NOTIFY_EVENT_OUT,
    SOCK_NOTIFY_EVENT_REMOVE, SOCK_NOTIFY_OP_ENABLE, SOCK_NOTIFY_OP_REMOVE,
    SOCK_NOTIFY_REGISTER_EVENT_HANGUP, SOCK_NOTIFY_REGISTER_EVENT_IN,
    SOCK_NOTIFY_REGISTER_EVENT_OUT, SOCK_NOTIFY_REGISTRATION, SOCK_NOTIFY_TRIGGER_LEVEL,
    SOCK_NOTIFY_TRIGGER_ONESHOT, SOCKET,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::core::{s, w};

use qos::Qos;

use super::slab::Slab;
use crate::io::ready_bits as bits;
use crate::platform::{Interest, IoSource, RegReady};
use crate::runtime::{self, Waiters};
use crate::task::WorkerPool;

/// How long a spare drainer waits for a completion before it may exit.
const IDLE: Duration = Duration::from_secs(10);
/// Drainers run tasks of arbitrary futures: the worker stack (a reserve:
/// only touched pages cost RSS).
const STACK: usize = 1 << 20;

// The completion key carries a 64-bit slab token.
const _: () = assert!(
    usize::BITS == 64,
    "rt: the Windows reactor needs 64-bit completion keys"
);

/// Windows socket (`AsRawSocket`).
pub(crate) type RawIo = RawSocket;
/// The socket a registration owns.
pub(crate) type OwnedIo = OwnedSocket;

type ProcessSocketNotificationsFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *mut SOCK_NOTIFY_REGISTRATION,
    u32,
    u32,
    *mut OVERLAPPED_ENTRY,
    *mut u32,
) -> u32;

#[derive(Debug)]
struct Port {
    iocp: OwnedHandle,
    psn: ProcessSocketNotificationsFn,
    keys: Slab<Arc<Key>>,
    drainers: Drainers,
}

fn port() -> io::Result<&'static Port> {
    /// A failed `init`: its kind, and the OS code when there was one.
    type Failed = (io::ErrorKind, Option<i32>);
    static PORT: OnceLock<Result<Port, Failed>> = OnceLock::new();
    let port = PORT
        .get_or_init(|| init().map_err(|e| (e.kind(), e.raw_os_error())))
        .as_ref()
        .map_err(|&(kind, code)| code.map_or_else(|| kind.into(), io::Error::from_raw_os_error))?;
    // The first drainer, started by whoever sees none (again, after a thread
    // that failed to start): a port without one would never be drained.
    if unpack(port.drainers.state.load(Ordering::Acquire)).0 == 0 {
        port.drainers.start_with(port, rule::first)?;
    }
    Ok(port)
}

fn init() -> io::Result<Port> {
    // SAFETY: system DLL by name from System32; never unloaded.
    let ws2 = unsafe {
        LoadLibraryExW(
            w!("ws2_32.dll"),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if ws2.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid module handle and NUL-terminated name.
    let sym = unsafe { GetProcAddress(ws2, s!("ProcessSocketNotifications")) }
        .ok_or(io::ErrorKind::Unsupported)?;
    // SAFETY: the export has exactly this signature (winsock2.h).
    let psn = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ProcessSocketNotificationsFn>(
            sym,
        )
    };
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    // SAFETY: create a fresh port; the kernel runs up to `cpus` of its
    // waiters at once (see `Drainers`).
    let iocp = unsafe {
        CreateIoCompletionPort(
            INVALID_HANDLE_VALUE,
            std::ptr::null_mut(),
            0,
            u32::try_from(cpus).unwrap_or(u32::MAX),
        )
    };
    if iocp.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: freshly created handle, owned from here on.
    let iocp = unsafe { OwnedHandle::from_raw_handle(iocp) };
    Ok(Port {
        iocp,
        psn,
        keys: Slab::new(),
        drainers: Drainers::new(cpus),
    })
}

/// The port's drainer threads, in one word so that every transition sees
/// the others: `threads`, of them `waiting` on the port, and `running` a
/// task. Invariants, each kept by the one compare-and-swap that could break
/// it:
/// - a drainer starts a task only while another one is waiting ([`admit`]);
/// - a waiter leaves (exits) only if another one stays waiting, or no
///   drainer runs a task ([`retire`]): so a running task always has a
///   waiter behind it, and `running < threads <= cpus` keeps the kernel's
///   concurrency limit (it counts drainers not blocked in the kernel) from
///   holding that waiter back;
/// - the last drainer never exits.
///
/// Blocking inside a task is covered by the first invariant whatever the
/// blocking is (`rt::run`, a std lock, a long computation), which is also
/// why [`WorkerPool::block`] has nothing to add. A task blocked in a user-mode
/// spin would only hold back other drainers, never the waiter.
///
/// [`admit`]: Waiters::admit
/// [`retire`]: Drainers::retire
#[derive(Debug)]
struct Drainers {
    state: AtomicU64,
    /// A task ran on a drainer since the last spare timeout: keep the spare.
    needed: AtomicBool,
    cpus: usize,
}

/// `Drainers::state` fields, 21 bits each.
const fn pack(threads: u64, waiting: u64, running: u64) -> u64 {
    threads | waiting << 21 | running << 42
}

const fn unpack(s: u64) -> (u64, u64, u64) {
    const M: u64 = (1 << 21) - 1;
    (s & M, s >> 21 & M, s >> 42 & M)
}

/// The drainer state transitions, `(threads, waiting, running)` → next or
/// `None` (refused); shared by [`Drainers`] and its model test.
#[expect(
    clippy::unnecessary_wraps,
    reason = "every rule has the shape of the compare-and-swap closure"
)]
mod rule {
    type S = (u64, u64, u64);

    /// One more thread, up to `cpus`.
    pub(super) fn start((t, w, r): S, cpus: u64) -> Option<S> {
        (t < cpus).then_some((t + 1, w, r))
    }

    /// The first thread: only while there is none.
    pub(super) fn first((t, w, r): S) -> Option<S> {
        (t == 0).then_some((1, w, r))
    }

    /// A thread that failed to start.
    pub(super) fn unstart((t, w, r): S) -> Option<S> {
        Some((t - 1, w, r))
    }

    /// A drainer enters the port.
    pub(super) fn wait((t, w, r): S) -> Option<S> {
        Some((t, w + 1, r))
    }

    /// A drainer leaves the port with completions (or to wait again).
    pub(super) fn dequeue((t, w, r): S) -> Option<S> {
        Some((t, w - 1, r))
    }

    /// A drainer that left the port runs a task: only with a waiter behind it.
    pub(super) fn admit((t, w, r): S) -> Option<S> {
        (w > 0).then_some((t, w, r + 1))
    }

    /// Its task returned.
    pub(super) fn release((t, w, r): S) -> Option<S> {
        Some((t, w, r - 1))
    }

    /// A waiter exits: never the last thread, and never the last waiter
    /// while a task runs.
    pub(super) fn retire((t, w, r): S) -> Option<S> {
        (t > 1 && (w > 1 || r == 0)).then(|| (t - 1, w - 1, r))
    }
}

impl Drainers {
    const fn new(cpus: usize) -> Self {
        Self {
            state: AtomicU64::new(0),
            needed: AtomicBool::new(false),
            cpus,
        }
    }

    fn update(&self, f: impl FnMut((u64, u64, u64)) -> Option<(u64, u64, u64)>) -> bool {
        let mut f = f;
        let mut cur = self.state.load(Ordering::Acquire);
        loop {
            let Some((t, w, r)) = f(unpack(cur)) else {
                return false;
            };
            match self.state.compare_exchange_weak(
                cur,
                pack(t, w, r),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Start one more drainer if the CPU count allows.
    fn start(&self, port: &'static Port) -> io::Result<()> {
        self.start_with(port, |s| rule::start(s, self.cpus as u64))
    }

    /// Start one more drainer if `rule` counts it.
    fn start_with(
        &self,
        port: &'static Port,
        rule: impl FnMut((u64, u64, u64)) -> Option<(u64, u64, u64)>,
    ) -> io::Result<()> {
        if !self.update(rule) {
            return Ok(());
        }
        let started = std::thread::Builder::new()
            .name("rt-iocp".into())
            .stack_size(STACK)
            .spawn(move || drain(port));
        started.map(drop).inspect_err(|_| {
            self.update(rule::unstart);
        })
    }

    /// A waiter whose wait timed out leaves, if the invariants allow.
    fn retire(&self) -> bool {
        self.update(rule::retire)
    }
}

impl WorkerPool for Drainers {
    fn block(&self) {}
    fn unblock(&self) {}
}

impl Waiters for Drainers {
    fn admit(&self) -> bool {
        let admitted = self.update(rule::admit);
        if admitted {
            self.needed.store(true, Ordering::Relaxed);
        }
        admitted
    }

    fn release(&self) {
        self.update(rule::release);
    }
}

/// One drainer: dequeue notifications in batches until retired.
fn drain(port: &'static Port) {
    let mut entries = [OVERLAPPED_ENTRY::default(); 64];
    let d = &port.drainers;
    loop {
        // The last drainer waits forever (no idle wakeups); a spare for
        // `IDLE` at a time.
        let spare = unpack(d.state.load(Ordering::Acquire)).0 > 1;
        d.update(rule::wait);
        let mut n = 0u32;
        // SAFETY: `entries` holds `len` writable entries; port lives for the process.
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                port.iocp.as_raw_handle(),
                entries.as_mut_ptr(),
                entries.len() as u32,
                &raw mut n,
                if spare {
                    IDLE.as_millis() as u32
                } else {
                    INFINITE
                },
                0,
            )
        };
        if ok == 0 {
            // SAFETY: reads this thread's last error, nothing else.
            let err = unsafe { GetLastError() };
            // Anything but a timeout would only fail again at once: a busy
            // loop in place of the port's only consumer. Fail loudly.
            assert!(
                err == WAIT_TIMEOUT,
                "rt: GetQueuedCompletionStatusEx failed: {}",
                io::Error::from_raw_os_error(err as i32)
            );
            // A spare not needed since its last timeout leaves; otherwise
            // wait again.
            if spare && !d.needed.swap(false, Ordering::Relaxed) && d.retire() {
                return;
            }
            d.update(rule::dequeue);
            continue;
        }
        let none_waiting = {
            let mut waiting = 0;
            d.update(|s| {
                waiting = s.1 - 1;
                rule::dequeue(s)
            });
            waiting == 0
        };
        // Nobody left on the port: the first task goes to the lane this time
        // (`admit` refuses), and a spare starts for the next one.
        if none_waiting {
            let _ = d.start(port);
        }
        // One lane lock per batch of woken tasks, not per completion; the
        // first one runs here.
        runtime::run_first(d, || mark_all(port, &entries[..n as usize]));
    }
}

/// A registration's readiness cell and socket, closed with the last count
/// (the slab's, taken on the final `REMOVE`, or the [`OsIo`]'s, whichever
/// goes last).
#[derive(Debug)]
struct Key {
    ready: Arc<RegReady>,
    socket: OwnedSocket,
    /// Serializes re-arms ([`OsIo::arm`]).
    arming: Mutex<()>,
}

/// Report one dequeued batch of notifications.
fn mark_all(port: &Port, entries: &[OVERLAPPED_ENTRY]) {
    for e in entries {
        let token = e.lpCompletionKey as u64;
        let events = e.dwNumberOfBytesTransferred;
        // REMOVE is the last notification for a registration: its slot goes
        // (the key's last count may close the socket, after the mark).
        // Anything else for a token already removed is stale: skipped.
        let key = if events & SOCK_NOTIFY_EVENT_REMOVE != 0 {
            port.keys.remove(token)
        } else {
            port.keys.get(token)
        };
        let Some(key) = key else { continue };
        // One-shot: the registration is now disabled in both directions.
        // Waking runs arbitrary wakers, and the key's last count may drop
        // some: a panic must not end a drainer (nor unwind into the OS).
        crate::task::contain(move || {
            key.ready
                .mark(ready_bits(events), Interest::READ_WRITE.bits());
        });
    }
}

fn ready_bits(events: u32) -> u8 {
    let mut out = 0;
    if events & SOCK_NOTIFY_EVENT_IN != 0 {
        out |= bits::READABLE;
    }
    if events & SOCK_NOTIFY_EVENT_OUT != 0 {
        out |= bits::WRITABLE;
    }
    // Errors / hangup / removal: wake both sides so the next I/O call reports it.
    if events & (SOCK_NOTIFY_EVENT_ERR | SOCK_NOTIFY_EVENT_HANGUP | SOCK_NOTIFY_EVENT_REMOVE) != 0 {
        out |= bits::BOTH;
    }
    out
}

fn filter(interest: Interest) -> u16 {
    let mut f = SOCK_NOTIFY_REGISTER_EVENT_HANGUP;
    if interest.contains(Interest::READABLE) {
        f |= SOCK_NOTIFY_REGISTER_EVENT_IN;
    }
    if interest.contains(Interest::WRITABLE) {
        f |= SOCK_NOTIFY_REGISTER_EVENT_OUT;
    }
    f as u16
}

/// One socket's `ProcessSocketNotifications` registration.
#[derive(Debug)]
pub(crate) struct OsIo {
    key: Arc<Key>,
    /// The completion key: `key`'s slot in the port's slab, which holds a
    /// second count until the final `REMOVE`.
    token: u64,
    port: &'static Port,
}

impl IoSource for OsIo {
    /// `_qos` is not needed: the drain thread only marks readiness; the woken
    /// task runs on its runtime's lane at that lane's priority.
    fn new(
        socket: OwnedIo,
        interest: Interest,
        ready: &Arc<RegReady>,
        _qos: Qos,
    ) -> io::Result<Self> {
        let port = port()?;
        let key = Arc::new(Key {
            ready: Arc::clone(ready),
            socket,
            arming: Mutex::new(()),
        });
        // In the slab before the first ENABLE: a completion may follow at once.
        let token = port
            .keys
            .insert(Arc::clone(&key))
            .ok_or(io::ErrorKind::OutOfMemory)?;
        if let Err(e) = ctl(port, &key, token, SOCK_NOTIFY_OP_ENABLE, filter(interest)) {
            // Moves the generation on: a stray notification would be stale.
            drop(port.keys.remove(token));
            return Err(e);
        }
        Ok(Self { key, token, port })
    }

    fn raw(&self) -> RawIo {
        self.key.socket.as_raw_socket()
    }

    /// One-shot registrations disable themselves on every notification; if the
    /// socket is already ready, enabling queues a completion right away.
    ///
    /// An ENABLE replaces the filter, so two re-arms racing (a reader's and a
    /// writer's) must not let the older, narrower mask land last: the mask is
    /// read afresh under the key's lock, so the last ENABLE carries every
    /// direction armed before it (`_interest` may already be stale).
    fn arm(&self, _interest: Interest) -> io::Result<()> {
        let _arming = self
            .key
            .arming
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let armed = self.key.ready.armed();
        if armed.bits() == 0 {
            // A notification disarmed it meanwhile and woke the waiters,
            // which re-arm from a fresh poll.
            return Ok(());
        }
        ctl(
            self.port,
            &self.key,
            self.token,
            SOCK_NOTIFY_OP_ENABLE,
            filter(armed),
        )
    }
}

/// Apply `operation` to `key`'s socket, with `token` as the completion key.
fn ctl(port: &Port, key: &Key, token: u64, operation: u32, events: u16) -> io::Result<()> {
    let mut reg = SOCK_NOTIFY_REGISTRATION {
        socket: key.socket.as_raw_socket() as SOCKET,
        completionKey: token as usize as *mut std::ffi::c_void,
        eventFilter: events,
        operation: operation as u8,
        triggerFlags: (SOCK_NOTIFY_TRIGGER_LEVEL | SOCK_NOTIFY_TRIGGER_ONESHOT) as u8,
        registrationResult: 0,
    };
    // SAFETY: one valid registration; no completions requested, so no wait.
    let rc = unsafe {
        (port.psn)(
            port.iocp.as_raw_handle(),
            1,
            &raw mut reg,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    match (rc, reg.registrationResult) {
        (0 | WAIT_TIMEOUT, 0) => Ok(()),
        (_, 0) => Err(io::Error::from_raw_os_error(rc as i32)),
        (_, r) => Err(io::Error::from_raw_os_error(r as i32)),
    }
}

impl Drop for OsIo {
    /// Request removal and return: the drainer that dequeues the final
    /// `REMOVE` frees the slot, and the socket closes with the key's last count.
    ///
    /// A `REMOVE` that fails queues no `REMOVE` notification, so nothing
    /// would ever free the slot: free it here (Microsoft's sample does the
    /// same: "get rid of the socket and context"). A notification still
    /// queued for the token finds its generation moved on and is skipped (the
    /// key is a token, never a pointer), a drainer that already looked the key
    /// up holds its own count, and closing the socket with the last count
    /// deregisters whatever registration is left.
    fn drop(&mut self) {
        if ctl(self.port, &self.key, self.token, SOCK_NOTIFY_OP_REMOVE, 0).is_err() {
            drop(self.port.keys.remove(self.token));
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    /// A `REMOVE` that fails (here: on a "port" that is an event, so the
    /// whole call fails) frees the slot and closes the socket instead of
    /// leaking both.
    #[test]
    fn a_failed_remove_frees_the_slot_and_socket() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use windows_sys::Win32::System::Threading::CreateEventW;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (mut server, _) = listener.accept().expect("accept");
        // SAFETY: plain unnamed event, owned below.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!event.is_null(), "event");
        let port: &'static Port = Box::leak(Box::new(Port {
            // SAFETY: fresh handle, owned from here on.
            iocp: unsafe { OwnedHandle::from_raw_handle(event) },
            psn: init().expect("port").psn,
            keys: Slab::new(),
            drainers: Drainers::new(1),
        }));
        let key = Arc::new(Key {
            ready: Arc::new(RegReady::new(Interest::READ_WRITE)),
            socket: OwnedSocket::from(client),
            arming: Mutex::new(()),
        });
        let token = port.keys.insert(Arc::clone(&key)).expect("room");
        let socket = Arc::downgrade(&key);
        drop(OsIo { key, token, port });
        assert!(port.keys.get(token).is_none(), "slot freed");
        assert!(socket.upgrade().is_none(), "socket closed");
        let mut buf = [0u8; 1];
        assert_eq!(server.read(&mut buf).expect("read"), 0, "peer sees EOF");
    }

    /// Where one modelled drainer is.
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    enum At {
        /// Not started (or exited).
        Gone,
        /// Started, not yet on the port.
        Starting,
        Waiting,
        /// Off the port with completions, deciding.
        Dequeued,
        Running,
    }

    /// Every interleaving of three drainers (CPU count 3), from one started
    /// thread: whenever a drainer runs a task another one waits on the port
    /// (or is about to), the last thread never exits, and `running` stays
    /// below `threads` (the kernel's concurrency limit never holds the
    /// waiter back).
    #[test]
    fn a_running_task_always_leaves_a_waiter() {
        use std::collections::{HashSet, VecDeque};
        type World = ((u64, u64, u64), [At; 3]);
        let start: World = ((1, 0, 0), [At::Starting, At::Gone, At::Gone]);
        let mut seen = HashSet::from([start]);
        let mut todo = VecDeque::from([start]);
        while let Some((s, at)) = todo.pop_front() {
            let (t, w, r) = s;
            let live = at.iter().filter(|&&a| a != At::Gone).count() as u64;
            assert_eq!(t, live, "threads counted: {at:?}");
            assert_eq!(
                w,
                at.iter().filter(|&&a| a == At::Waiting).count() as u64,
                "waiting"
            );
            assert_eq!(
                r,
                at.iter().filter(|&&a| a == At::Running).count() as u64,
                "running"
            );
            assert!(t >= 1, "the last thread never exits");
            if r > 0 {
                assert!(
                    at.iter()
                        .any(|&a| matches!(a, At::Waiting | At::Starting | At::Dequeued)),
                    "a running task leaves a waiter: {at:?}"
                );
                assert!(r < t, "concurrency: {s:?}");
            }
            for i in 0..3 {
                let mut next = Vec::new();
                let set = |a: At| {
                    let mut n = at;
                    n[i] = a;
                    n
                };
                match at[i] {
                    At::Gone => {}
                    At::Starting => next.push((rule::wait(s), set(At::Waiting))),
                    At::Waiting => {
                        next.push((rule::dequeue(s), set(At::Dequeued)));
                        next.push((rule::retire(s), set(At::Gone)));
                    }
                    At::Dequeued => {
                        // Nobody waiting: a spare starts (in a free slot).
                        if s.1 == 0
                            && let Some(j) = at.iter().position(|&a| a == At::Gone)
                            && let Some(n) = rule::start(s, 3)
                        {
                            let mut started = set(At::Dequeued);
                            started[j] = At::Starting;
                            next.push((Some(n), started));
                        }
                        next.push((rule::admit(s), set(At::Running)));
                        next.push((rule::wait(s), set(At::Waiting)));
                    }
                    At::Running => next.push((rule::release(s), set(At::Dequeued))),
                }
                for (n, a) in next {
                    if let Some(n) = n
                        && seen.insert((n, a))
                    {
                        todo.push_back((n, a));
                    }
                }
            }
        }
        assert!(
            seen.iter().any(|(s, _)| s.2 == 2),
            "explored two tasks running at once"
        );
    }

    /// Only a port with no drainer starts its first one: racing callers
    /// start one, and a thread that failed to start (`unstart`) lets the
    /// next caller try again.
    #[test]
    fn the_first_drainer_starts_once_and_after_a_failure() {
        let none = (0, 0, 0);
        let one = rule::first(none).expect("first start");
        assert_eq!(rule::first(one), None, "a racing caller starts none");
        assert_eq!(rule::unstart(one), Some(none), "a failed start");
        assert!(rule::first(none).is_some(), "retried by the next caller");
    }
}
