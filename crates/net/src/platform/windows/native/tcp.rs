//! Non-blocking Winsock TCP on `rt`'s reactor: async name resolution
//! (`GetAddrInfoExW`, completed on the OS resolver's own threads), Happy
//! Eyeballs connect (RFC 8305, 250 ms stagger), `TCP_NODELAY`.
//!
//! Every wait is a [`rt::Registration`] readiness wait on `rt`'s reactor
//! (one `ProcessSocketNotifications` port): this module adds no thread,
//! and which thread runs a woken task is `rt`'s business.

use std::cell::UnsafeCell;
use std::future::poll_fn;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::net::{IpAddr, SocketAddr};
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::ptr::{null, null_mut};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rt::sync::oneshot;
use rt::{Interest, Registration};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::System::IO::OVERLAPPED;

use super::super::ffi::wide;
use super::Timer;
use crate::error::NetError;

/// RFC 8305 §5 "Connection Attempt Delay".
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);
/// RFC 8305 §5's floor for that delay (100 ms recommended, 10 ms at least):
/// the pacing kept once an attempt has failed.
const MIN_ATTEMPT_DELAY: Duration = Duration::from_millis(100);

/// When the next address may start: the attempt delay after the last start,
/// brought forward to its floor once an attempt has failed since (a failed
/// attempt left the race, so the delay would only hold the next one back;
/// the floor keeps fast refusals from bursting SYNs at every address).
#[derive(Debug, Clone, Copy)]
struct Pacing {
    started: Instant,
    failed: bool,
}

impl Pacing {
    /// An attempt went out at `now`: the next one's start.
    fn started(&mut self, now: Instant) -> Instant {
        *self = Self {
            started: now,
            failed: false,
        };
        now + ATTEMPT_DELAY
    }

    /// An attempt failed: the next one's start, if that moved it.
    fn failed(&mut self) -> Option<Instant> {
        (!std::mem::replace(&mut self.failed, true)).then(|| self.started + MIN_ATTEMPT_DELAY)
    }
}

/// `WSAStartup` once per process (never paired with `WSACleanup`, like std).
pub(super) fn startup() -> io::Result<()> {
    static INIT: OnceLock<i32> = OnceLock::new();
    let rc = *INIT.get_or_init(|| {
        let mut data = MaybeUninit::<ws::WSADATA>::zeroed();
        // SAFETY: out-pointer to a WSADATA; version 2.2.
        unsafe { ws::WSAStartup(0x0202, data.as_mut_ptr()) }
    });
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

pub(super) fn last_error() -> io::Error {
    // SAFETY: no preconditions.
    io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() })
}

/// A connected, non-blocking TCP socket registered with `rt`'s reactor.
///
/// One reader task and one writer task may wait concurrently (the
/// registration keeps a waker per direction). The registration owns the
/// socket and closes it once deregistered.
#[derive(Debug)]
pub(crate) struct Socket {
    reg: Registration,
}

impl Socket {
    fn raw(&self) -> ws::SOCKET {
        self.reg.as_raw_socket() as ws::SOCKET
    }

    fn try_recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as i32;
        // SAFETY: `buf` is `len` writable bytes; recv only writes into them.
        let n = unsafe { ws::recv(self.raw(), buf.as_mut_ptr().cast(), len, 0) };
        if n == ws::SOCKET_ERROR {
            Err(last_error())
        } else {
            Ok(n as usize)
        }
    }

    /// One non-blocking `send` (no readiness wait).
    pub(crate) fn try_send(&self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(i32::MAX as usize) as i32;
        // SAFETY: `buf` is `len` readable bytes.
        let n = unsafe { ws::send(self.raw(), buf.as_ptr(), len, 0) };
        if n == ws::SOCKET_ERROR {
            Err(last_error())
        } else {
            Ok(n as usize)
        }
    }

    /// Receive into `buf` (uninitialized is fine); `Ok(0)` = peer closed.
    /// Tries the socket first, so data already queued costs no readiness wait.
    pub(crate) fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        match self.try_recv(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            r => return Poll::Ready(r),
        }
        self.reg
            .poll_io(cx, Interest::READABLE, || self.try_recv(buf))
    }

    /// Send a prefix of `buf`.
    pub(crate) fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.try_send(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            r => return Poll::Ready(r),
        }
        self.reg
            .poll_io(cx, Interest::WRITABLE, || self.try_send(buf))
    }

    /// Send all of `buf`.
    pub(crate) async fn send_all(&self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = poll_fn(|cx| self.poll_send(cx, buf)).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    /// An idle pooled connection is unusable when the peer closed it, reset
    /// it or sent something unsolicited: one non-blocking peek.
    pub(crate) fn is_stale(&self) -> bool {
        let mut b = [MaybeUninit::<u8>::uninit()];
        // SAFETY: one writable byte; MSG_PEEK leaves the queue untouched.
        let n = unsafe { ws::recv(self.raw(), b.as_mut_ptr().cast(), 1, ws::MSG_PEEK) };
        // SAFETY: no preconditions.
        n != ws::SOCKET_ERROR || unsafe { ws::WSAGetLastError() } != ws::WSAEWOULDBLOCK
    }

    /// [`Self::is_stale`] once the socket turns readable; until then `cx`
    /// is woken by the reactor when it does (no polling).
    pub(crate) fn poll_closed(&self, cx: &mut Context<'_>) -> bool {
        loop {
            match self.reg.poll_ready(cx, Interest::READABLE) {
                Poll::Pending => return false,
                Poll::Ready(Err(_)) => return true,
                Poll::Ready(Ok(_)) if self.is_stale() => return true,
                // Readiness left over from the last response: re-arm.
                Poll::Ready(Ok(ev)) => self.reg.clear_ready(ev),
            }
        }
    }

    /// Half-close the send side (best effort).
    pub(crate) fn shutdown_send(&self) {
        // SAFETY: valid socket.
        unsafe { ws::shutdown(self.raw(), ws::SD_SEND) };
    }

    pub(crate) fn shutdown_both(&self) {
        // SAFETY: valid socket.
        unsafe { ws::shutdown(self.raw(), ws::SD_BOTH) };
    }

    /// The kernel's smoothed round-trip estimate (`SIO_TCP_INFO`, Windows 10
    /// 1703+); `None` when unavailable.
    pub(crate) fn rtt(&self) -> Option<Duration> {
        let version = 0u32;
        let mut info = ws::TCP_INFO_v0::default();
        let mut out = 0u32;
        // SAFETY: valid socket; the input is the `TCP_INFO` version, the
        // output one `TCP_INFO_v0`, synchronous (no overlapped / routine).
        let r = unsafe {
            ws::WSAIoctl(
                self.raw(),
                ws::SIO_TCP_INFO,
                (&raw const version).cast(),
                size_of::<u32>() as u32,
                (&raw mut info).cast(),
                size_of::<ws::TCP_INFO_v0>() as u32,
                &raw mut out,
                null_mut(),
                None,
            )
        };
        (r == 0).then(|| Duration::from_micros(info.RttUs.into()))
    }

    /// Outbound traffic yields to everything else on the link: TCP's LEDBAT
    /// scavenger mode (`SIO_SET_PRIORITY_HINT` = `IoPriorityHintVeryLow`,
    /// Windows 10 1809+), the hint `WinHTTP` sets for `Qos::Background`.
    /// Best effort: older builds keep normal priority.
    pub(crate) fn yield_link(&self) {
        // `IoPriorityHintVeryLow` (`PRIORITY_HINT`, wdm.h).
        let very_low: i32 = 0;
        let mut out = 0u32;
        // SAFETY: valid socket; the input is one `PRIORITY_HINT`, no output
        // buffer, synchronous (no overlapped / completion routine).
        unsafe {
            ws::WSAIoctl(
                self.raw(),
                ws::SIO_SET_PRIORITY_HINT,
                (&raw const very_low).cast(),
                size_of::<i32>() as u32,
                null_mut(),
                0,
                &raw mut out,
                null_mut(),
                None,
            )
        };
    }
}

/// `sockaddr_in` / `sockaddr_in6` for `addr`.
pub(super) fn sockaddr(addr: &SocketAddr) -> (ws::SOCKADDR_INET, i32) {
    let mut sa = ws::SOCKADDR_INET::default();
    match addr {
        SocketAddr::V4(a) => {
            let mut v4 = ws::SOCKADDR_IN {
                sin_family: ws::AF_INET,
                sin_port: a.port().to_be(),
                ..Default::default()
            };
            v4.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.ip().octets());
            sa.Ipv4 = v4;
            (sa, size_of::<ws::SOCKADDR_IN>() as i32)
        }
        SocketAddr::V6(a) => {
            let mut v6 = ws::SOCKADDR_IN6 {
                sin6_family: ws::AF_INET6,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                ..Default::default()
            };
            v6.sin6_addr.u.Byte = a.ip().octets();
            v6.Anonymous.sin6_scope_id = a.scope_id();
            sa.Ipv6 = v6;
            (sa, size_of::<ws::SOCKADDR_IN6>() as i32)
        }
    }
}

/// `addr` back from a `SOCKADDR` the resolver filled in.
///
/// # Safety
/// `sa` points to `len` readable bytes of a socket address.
unsafe fn from_sockaddr(sa: *const ws::SOCKADDR, len: usize) -> Option<SocketAddr> {
    if sa.is_null() || len < size_of::<ws::SOCKADDR_IN>() {
        return None;
    }
    // SAFETY: caller contract (readable, maybe unaligned); `sa_family`, an
    // `ADDRESS_FAMILY` (u16), is the first field of every variant.
    let family: ws::ADDRESS_FAMILY = unsafe { sa.cast::<ws::ADDRESS_FAMILY>().read_unaligned() };
    match family {
        ws::AF_INET => {
            // SAFETY: an AF_INET address of at least `sizeof(sockaddr_in)` bytes.
            let v4 = unsafe { sa.cast::<ws::SOCKADDR_IN>().read_unaligned() };
            // SAFETY: every variant of `S_un` is the same 4 bytes.
            let ip = unsafe { v4.sin_addr.S_un.S_addr }.to_ne_bytes();
            Some(SocketAddr::from((ip, u16::from_be(v4.sin_port))))
        }
        ws::AF_INET6 if len >= size_of::<ws::SOCKADDR_IN6>() => {
            // SAFETY: an AF_INET6 address of `sizeof(sockaddr_in6)` bytes.
            let v6 = unsafe { sa.cast::<ws::SOCKADDR_IN6>().read_unaligned() };
            // SAFETY: `Byte` covers the whole union.
            let ip = std::net::Ipv6Addr::from(unsafe { v6.sin6_addr.u.Byte });
            // SAFETY: `sin6_scope_id` covers the whole union.
            let scope = unsafe { v6.Anonymous.sin6_scope_id };
            Some(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip,
                u16::from_be(v6.sin6_port),
                v6.sin6_flowinfo,
                scope,
            )))
        }
        _ => None,
    }
}

/// A non-blocking connect in progress.
struct Attempt {
    sock: Socket,
}

impl Attempt {
    fn start(addr: &SocketAddr) -> io::Result<Self> {
        startup()?;
        let af = if addr.is_ipv4() {
            ws::AF_INET
        } else {
            ws::AF_INET6
        };
        // SAFETY: plain socket creation; overlapped flag as std uses (required
        // by ProcessSocketNotifications), never inherited.
        let raw = unsafe {
            ws::WSASocketW(
                i32::from(af),
                ws::SOCK_STREAM,
                ws::IPPROTO_TCP,
                null(),
                0,
                ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if raw == ws::INVALID_SOCKET {
            return Err(last_error());
        }
        // SAFETY: a fresh socket we own from here on (closed on every path).
        let owned = unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) };
        let mut on = 1u32;
        // SAFETY: valid socket; FIONBIO takes a u32 flag.
        if unsafe { ws::ioctlsocket(raw, ws::FIONBIO, &raw mut on) } != 0 {
            return Err(last_error());
        }
        let one: i32 = 1;
        // SAFETY: valid socket; TCP_NODELAY takes a 4-byte BOOL. Best effort.
        unsafe {
            ws::setsockopt(
                raw,
                ws::IPPROTO_TCP,
                ws::TCP_NODELAY,
                (&raw const one).cast(),
                size_of::<i32>() as i32,
            )
        };
        let (sa, len) = sockaddr(addr);
        // SAFETY: `sa` is a valid address of `len` bytes.
        if unsafe { ws::connect(raw, (&raw const sa).cast(), len) } != 0 {
            let e = last_error();
            if e.raw_os_error() != Some(ws::WSAEWOULDBLOCK) {
                return Err(e);
            }
        }
        // Registered once connecting: an unconnected socket's readiness is meaningless.
        let reg = Registration::new(owned, Interest::READ_WRITE)?;
        Ok(Self {
            sock: Socket { reg },
        })
    }

    /// Writable alone = connected. A failed connect also reports readable
    /// (an error notification marks both directions, and a client socket
    /// that sent nothing has nothing to read otherwise), and only then is
    /// `SO_ERROR` asked for the reason: on a fresh connection that call can
    /// block for a scheduler tick (10-25 ms in 1-8% of loopback connects)
    /// while the readiness says connected within microseconds.
    fn poll(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let ev = match self.sock.reg.poll_ready(cx, Interest::READ_WRITE) {
            Poll::Ready(Ok(ev)) => ev,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        };
        if !ev.is_readable() {
            return Poll::Ready(Ok(()));
        }
        let mut err: i32 = 0;
        let mut len = size_of::<i32>() as i32;
        // SAFETY: valid socket; `err` / `len` are a 4-byte out-buffer.
        let rc = unsafe {
            ws::getsockopt(
                self.sock.raw(),
                ws::SOL_SOCKET,
                ws::SO_ERROR,
                (&raw mut err).cast(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Poll::Ready(Err(last_error()));
        }
        if err != 0 {
            return Poll::Ready(Err(io::Error::from_raw_os_error(err)));
        }
        // Readable and no error: the server spoke first. Connected.
        Poll::Ready(Ok(()))
    }
}

/// Resolve `host` and connect to the first address that answers, racing
/// address families per RFC 8305 (`addrs` in the resolver's RFC 6724 order,
/// interleaved by family).
pub(crate) async fn connect(host: &str, port: u16) -> Result<Socket, NetError> {
    let addrs = resolve(host, port).await?;
    connect_any(interleave(addrs)).await
}

/// RFC 8305 §4: alternate families, starting with the resolver's first choice.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return addrs;
    };
    let v6_first = first.is_ipv6();
    let mut other = addrs
        .iter()
        .copied()
        .filter(|x| x.is_ipv6() != v6_first)
        .peekable();
    if other.peek().is_none() {
        return addrs;
    }
    let mut preferred = addrs.iter().copied().filter(|x| x.is_ipv6() == v6_first);
    let mut out = Vec::with_capacity(addrs.len());
    loop {
        match (preferred.next(), other.next()) {
            (None, None) => break,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
    out
}

async fn connect_any(addrs: Vec<SocketAddr>) -> Result<Socket, NetError> {
    let mut pending: Vec<Attempt> = Vec::new();
    let mut next = 0;
    let mut last: Option<io::Error> = None;
    // Only allocated when a second address may be raced.
    let mut stagger = Timer::default();
    let mut pacing = Pacing {
        started: Instant::now(),
        failed: false,
    };
    // A start failed before anything went out: the next address goes now.
    let mut unsent = false;
    poll_fn(|cx| {
        loop {
            let mut i = 0;
            while i < pending.len() {
                match pending[i].poll(cx) {
                    Poll::Ready(Ok(())) => return Poll::Ready(Ok(pending.swap_remove(i).sock)),
                    Poll::Ready(Err(e)) => {
                        last = Some(e);
                        drop(pending.swap_remove(i));
                        if next < addrs.len()
                            && let Some(at) = pacing.failed()
                        {
                            stagger.reset(at);
                        }
                    }
                    Poll::Pending => i += 1,
                }
            }
            let start_now = next < addrs.len()
                && (pending.is_empty() || std::mem::take(&mut unsent) || stagger.poll_expired(cx));
            if start_now {
                next += 1;
                match Attempt::start(&addrs[next - 1]) {
                    Ok(a) => {
                        pending.push(a);
                        let at = pacing.started(Instant::now());
                        if next < addrs.len() {
                            stagger.reset(at);
                        }
                    }
                    Err(e) => {
                        last = Some(e);
                        unsent = true;
                    }
                }
                continue;
            }
            if pending.is_empty() {
                let why = last
                    .take()
                    .map_or_else(|| "no address".to_owned(), |e| e.to_string());
                return Poll::Ready(Err(NetError::Connect(why)));
            }
            return Poll::Pending;
        }
    })
    .await
}

/// Resolver result list, freed on drop (also when nobody awaits it any more).
struct AddrList(*mut ws::ADDRINFOEXW);

// SAFETY: a heap list owned exclusively by this value.
unsafe impl Send for AddrList {}

impl Drop for AddrList {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: returned by GetAddrInfoExW, freed once.
            unsafe { ws::FreeAddrInfoExW(self.0) };
        }
    }
}

impl AddrList {
    fn addrs(&self, port: u16) -> Vec<SocketAddr> {
        // SAFETY: null or a node of the resolver's list (alive while `self` is).
        let nodes = std::iter::successors(unsafe { self.0.as_ref() }, |node| unsafe {
            node.ai_next.as_ref()
        });
        let mut out = Vec::new();
        for node in nodes {
            // SAFETY: `ai_addr` holds `ai_addrlen` bytes.
            if let Some(mut a) = unsafe { from_sockaddr(node.ai_addr, node.ai_addrlen) } {
                a.set_port(port);
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
        out
    }
}

/// One asynchronous `GetAddrInfoExW`. `#[repr(C)]` with the `OVERLAPPED`
/// first: the completion routine gets the lookup back from its pointer.
#[repr(C)]
struct Lookup {
    ov: UnsafeCell<OVERLAPPED>,
    result: UnsafeCell<*mut ws::ADDRINFOEXW>,
    cancel: UnsafeCell<HANDLE>,
    done: oneshot::Sender<Result<AddrList, i32>>,
}

// SAFETY: the cells are written by the OS before completion and read after
// it (ordered by the oneshot); `cancel` is written by the starting call only.
unsafe impl Send for Lookup {}
// SAFETY: as above.
unsafe impl Sync for Lookup {}

/// Completion routine (OS thread pool thread): reclaims the lent `Arc`.
unsafe extern "system" fn on_resolved(error: u32, _bytes: u32, ov: *const OVERLAPPED) {
    // SAFETY: `ov` is the first field of the `Lookup` lent in `resolve`.
    let lookup = unsafe { Arc::from_raw(ov.cast::<Lookup>()) };
    // SAFETY: the OS finished writing `result` before calling us.
    let list = AddrList(unsafe { *lookup.result.get() });
    let result = if error == 0 {
        Ok(list)
    } else {
        Err(error as i32)
    };
    // Completing wakes an arbitrary waker: never unwind into the OS thread.
    rt::os_callback(|| {
        let _ = lookup.done.complete(result);
    });
}

/// Cancels an outstanding lookup when the awaiting future is dropped.
struct CancelOnDrop<'a>(Option<&'a Lookup>);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(l) = self.0 {
            // SAFETY: the handle was written by the starting call; the routine
            // still runs (WSA_E_CANCELLED) and reclaims the lookup.
            unsafe { ws::GetAddrInfoExCancel(l.cancel.get()) };
        }
    }
}

fn dns_error(host: &str, code: i32) -> NetError {
    if matches!(code, ws::WSAHOST_NOT_FOUND | ws::WSANO_DATA) {
        NetError::Dns(format!("{host}: host name not resolved"))
    } else {
        NetError::Dns(format!("{host}: {}", io::Error::from_raw_os_error(code)))
    }
}

/// Issue the `GetAddrInfoExW` for `lookup` (hints never cross an await).
fn start_lookup(name: &[u16], lookup: &Lookup) -> i32 {
    let hints = ws::ADDRINFOEXW {
        ai_flags: ws::AI_ADDRCONFIG as i32,
        ai_family: i32::from(ws::AF_UNSPEC),
        ai_socktype: ws::SOCK_STREAM,
        ai_protocol: ws::IPPROTO_TCP,
        ..Default::default()
    };
    // SAFETY: NUL-terminated name; `lookup`'s cells outlive the operation
    // (the caller lent a count, reclaimed by `on_resolved`).
    unsafe {
        ws::GetAddrInfoExW(
            name.as_ptr(),
            null(),
            ws::NS_DNS,
            null(),
            &raw const hints,
            lookup.result.get(),
            null(),
            lookup.ov.get(),
            Some(on_resolved),
            lookup.cancel.get(),
        )
    }
}

/// Addresses of `host` (IP literals skip the resolver).
pub(crate) async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    startup().map_err(|e| NetError::Dns(e.to_string()))?;
    let name = wide(host);
    let (done, rx) = oneshot::channel();
    let lookup = Arc::new(Lookup {
        ov: UnsafeCell::new(OVERLAPPED::default()),
        result: UnsafeCell::new(null_mut()),
        cancel: UnsafeCell::new(null_mut()),
        done,
    });
    let lent = Arc::into_raw(Arc::clone(&lookup));
    let rc = start_lookup(&name, &lookup);
    // Pending: the OS calls the routine, which may be cancelled meanwhile.
    let guard = CancelOnDrop((rc == ws::WSA_IO_PENDING).then_some(&*lookup));
    if guard.0.is_none() {
        // Done inline, or failed: the OS calls no routine for that (its
        // documented example calls it itself), so call it here. One owner
        // of the lent count and the list either way.
        // SAFETY: the count lent above, which nothing else reclaims; the
        // call returned, so `result` is final.
        unsafe { on_resolved(rc as u32, 0, lent.cast()) };
    }
    let r = rx.await.unwrap_or(Err(ws::WSA_E_CANCELLED));
    std::mem::forget(guard);
    let list = r.map_err(|code| dns_error(host, code))?;
    let addrs = list.addrs(port);
    if addrs.is_empty() {
        return Err(NetError::Dns(format!("{host}: no addresses")));
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaves_families() {
        let a: SocketAddr = "[::1]:1".parse().expect("v6");
        let b: SocketAddr = "[::2]:1".parse().expect("v6");
        let c: SocketAddr = "127.0.0.1:1".parse().expect("v4");
        assert_eq!(interleave(vec![a, b, c]), vec![a, c, b]);
        assert_eq!(interleave(vec![c, a, b]), vec![c, a, b]);
        assert_eq!(interleave(vec![a, b]), vec![a, b]);
    }

    /// The next address waits the attempt delay after the last start, but
    /// only its floor once an attempt has failed (RFC 8305 §5).
    #[test]
    fn a_failed_attempt_brings_the_next_one_forward() {
        let t = Instant::now();
        let mut p = Pacing {
            started: t,
            failed: false,
        };
        assert_eq!(p.started(t), t + ATTEMPT_DELAY, "racing: the full delay");
        assert_eq!(p.failed(), Some(t + MIN_ATTEMPT_DELAY), "one failed: the floor");
        assert_eq!(p.failed(), None, "a second failure moves nothing");
        let t2 = t + Duration::from_millis(120);
        assert_eq!(p.started(t2), t2 + ATTEMPT_DELAY, "a new start: the full delay again");
        assert!(MIN_ATTEMPT_DELAY >= Duration::from_millis(10), "RFC 8305's hard floor");
    }

    #[test]
    fn sockaddr_roundtrip() {
        for s in ["127.0.0.1:8080", "[fe80::1%3]:443", "[::1]:1"] {
            let a: SocketAddr = s.parse().expect("addr");
            let (sa, len) = sockaddr(&a);
            // SAFETY: `sa` holds `len` bytes of a socket address.
            let back = unsafe { from_sockaddr((&raw const sa).cast(), len as usize) };
            assert_eq!(back, Some(a), "{s}");
            // The same bytes at an odd address (the resolver's buffers
            // promise no alignment): every field is read unaligned.
            let mut odd = vec![0u8; 1 + len as usize];
            // SAFETY: `sa` is `len` initialized bytes.
            odd[1..].copy_from_slice(unsafe { std::slice::from_raw_parts((&raw const sa).cast::<u8>(), len as usize) });
            // SAFETY: `odd[1..]` holds `len` bytes of a socket address.
            let back = unsafe { from_sockaddr(odd[1..].as_ptr().cast(), len as usize) };
            assert_eq!(back, Some(a), "{s}, unaligned");
        }
    }

    #[test]
    fn resolves_and_connects_loopback() {
        let (l, port) = crate::platform::windows::tests::listen();
        rt::run(async {
            let addrs = resolve("localhost", port).await.expect("resolve");
            assert!(addrs.iter().all(|a| a.port() == port), "{addrs:?}");
            let s = connect("127.0.0.1", port).await.expect("connect");
            let (mut peer, _) = l.accept().expect("accept");
            s.send_all(b"ping").await.expect("send");
            let mut got = [0u8; 4];
            std::io::Read::read_exact(&mut peer, &mut got).expect("read");
            assert_eq!(&got, b"ping");
            std::io::Write::write_all(&mut peer, b"pong").expect("write");
            let mut buf = [MaybeUninit::uninit(); 8];
            let n = poll_fn(|cx| s.poll_recv(cx, &mut buf)).await.expect("recv");
            assert_eq!(n, 4);
            assert!(!s.is_stale() || n == 4);
            drop(peer);
        });
        let dead = rt::run(connect("127.0.0.1", 1));
        assert!(matches!(dead, Err(NetError::Connect(_))), "{dead:?}");
        let bad = rt::run(resolve("net-test.invalid", 80));
        assert!(matches!(bad, Err(NetError::Dns(_))), "{bad:?}");
    }
}
