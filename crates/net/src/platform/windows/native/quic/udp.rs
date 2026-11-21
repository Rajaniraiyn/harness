//! A connected, non-blocking UDP socket on `rt`'s reactor: one per QUIC
//! connection, so the kernel demultiplexes by 4-tuple and the client's
//! connection ID can be empty.

use std::io;
use std::net::SocketAddr;
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::ptr::{null, null_mut};
use std::task::{Context, Poll};

use rt::{Interest, Registration};
use windows_sys::Win32::Networking::WinSock as ws;

use super::super::tcp::{last_error, sockaddr, startup};

/// `SIO_UDP_CONNRESET` (`_WSAIOW(IOC_VENDOR, 12)`).
const SIO_UDP_CONNRESET: u32 = 0x9800_000C;

const _: () = assert!(size_of::<ws::CMSGHDR>() == 16, "the control-buffer layout `try_recv` reads");

/// Largest receive the stack may coalesce (URO) into one buffer.
pub(crate) const MAX_COALESCED: usize = 65_000;

#[derive(Debug)]
pub(crate) struct Udp {
    reg: Registration,
    /// Receive offload is on: receives go through `WSARecvMsg`, which
    /// reports the segment size of a coalesced batch.
    recvmsg: ws::LPFN_WSARECVMSG,
}

/// `WSARecvMsg`, an extension function: looked up through a socket.
fn recvmsg_fn(s: ws::SOCKET) -> ws::LPFN_WSARECVMSG {
    let guid = ws::WSAID_WSARECVMSG;
    let mut f: ws::LPFN_WSARECVMSG = None;
    let mut n = 0u32;
    // SAFETY: the documented extension-function lookup; `f` is a function
    // pointer slot of the size passed.
    let r = unsafe {
        ws::WSAIoctl(
            s,
            ws::SIO_GET_EXTENSION_FUNCTION_POINTER,
            (&raw const guid).cast(),
            size_of_val(&guid) as u32,
            (&raw mut f).cast(),
            size_of_val(&f) as u32,
            &raw mut n,
            null_mut(),
            None,
        )
    };
    if r == 0 { f } else { None }
}

impl Udp {
    /// Bind an ephemeral port and connect it to `peer`.
    pub(crate) fn connect(peer: &SocketAddr) -> io::Result<Self> {
        startup()?;
        let af = if peer.is_ipv4() {
            ws::AF_INET
        } else {
            ws::AF_INET6
        };
        // SAFETY: plain socket creation; overlapped (ProcessSocketNotifications
        // needs it), never inherited.
        let raw = unsafe {
            ws::WSASocketW(
                i32::from(af),
                ws::SOCK_DGRAM,
                ws::IPPROTO_UDP,
                null(),
                0,
                ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if raw == ws::INVALID_SOCKET {
            return Err(last_error());
        }
        // SAFETY: a fresh socket we own from here on.
        let owned = unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) };
        let mut on = 1u32;
        // SAFETY: valid socket; FIONBIO takes a u32 flag.
        if unsafe { ws::ioctlsocket(raw, ws::FIONBIO, &raw mut on) } != 0 {
            return Err(last_error());
        }
        // An ICMP port-unreachable must not surface as WSAECONNRESET on the
        // next receive (QUIC treats it as loss; the idle timer decides).
        let off = 0u32;
        let mut ret = 0u32;
        // SAFETY: valid socket; the ioctl takes a 4-byte BOOL.
        unsafe {
            ws::WSAIoctl(
                raw,
                SIO_UDP_CONNRESET,
                (&raw const off).cast(),
                4,
                null_mut(),
                0,
                &raw mut ret,
                null_mut(),
                None,
            )
        };
        // Datagrams are sized by our own DPLPMTUD (conn.rs): never
        // fragment them.
        let one: i32 = 1;
        let (level, opt) = if peer.is_ipv4() {
            (ws::IPPROTO_IP, ws::IP_DONTFRAGMENT)
        } else {
            (ws::IPPROTO_IPV6, ws::IPV6_DONTFRAG)
        };
        // SAFETY: valid socket; a 4-byte BOOL option. Best effort.
        unsafe { ws::setsockopt(raw, level, opt, (&raw const one).cast(), 4) };
        let (sa, len) = sockaddr(peer);
        // SAFETY: `sa` is a valid address of `len` bytes (UDP connect does no I/O).
        if unsafe { ws::connect(raw, (&raw const sa).cast(), len) } != 0 {
            return Err(last_error());
        }
        // UDP receive offload (Windows 11): the stack may hand a burst of
        // equal-size datagrams from the peer over in one receive. Optional:
        // without it (older Windows, or the option refused) one each.
        let max = MAX_COALESCED as u32;
        // SAFETY: valid socket; a 4-byte DWORD option.
        let uro = unsafe {
            ws::setsockopt(raw, ws::IPPROTO_UDP, ws::UDP_RECV_MAX_COALESCED_SIZE, (&raw const max).cast(), 4)
        } == 0;
        let recvmsg = if uro { recvmsg_fn(raw) } else { None };
        let reg = Registration::new(owned, Interest::READ_WRITE)?;
        Ok(Self { reg, recvmsg })
    }

    /// Receives may hold several datagrams ([`MAX_COALESCED`] bytes).
    pub(crate) fn coalesces(&self) -> bool {
        self.recvmsg.is_some()
    }

    fn raw(&self) -> ws::SOCKET {
        self.reg.as_raw_socket() as ws::SOCKET
    }

    /// (bytes, segment size): a coalesced receive is datagrams of the
    /// segment size back to back, the last one possibly shorter.
    fn try_recv(&self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
        let Some(recvmsg) = self.recvmsg else {
            // SAFETY: `buf` is writable for its length.
            let n = unsafe { ws::recv(self.raw(), buf.as_mut_ptr(), buf.len() as i32, 0) };
            return if n == ws::SOCKET_ERROR {
                Err(last_error())
            } else {
                Ok((n as usize, n as usize))
            };
        };
        let mut data = ws::WSABUF {
            len: buf.len() as u32,
            buf: buf.as_mut_ptr(),
        };
        // One CMSGHDR (16 bytes) + its u32, 8-aligned.
        let mut control = [0u64; 4];
        let mut msg = ws::WSAMSG {
            name: null_mut(),
            namelen: 0,
            lpBuffers: &raw mut data,
            dwBufferCount: 1,
            Control: ws::WSABUF {
                len: size_of_val(&control) as u32,
                buf: control.as_mut_ptr().cast(),
            },
            dwFlags: 0,
        };
        let mut n = 0u32;
        // SAFETY: `msg` and the buffers it points at live across the call;
        // non-overlapped, so it completes (or fails) before returning.
        if unsafe { recvmsg(self.raw(), &raw mut msg, &raw mut n, null_mut(), None) } != 0 {
            return Err(last_error());
        }
        let n = n as usize;
        // The control buffer as the stack wrote it (64-bit, little-endian):
        // CMSGHDR { cmsg_len: usize, cmsg_level: i32, cmsg_type: i32 } in
        // words 0-1, its u32 data at the next 8-aligned offset (word 2).
        let (level, ty, value) = (control[1] as u32 as i32, (control[1] >> 32) as u32, control[2] as u32);
        let coalesced = msg.Control.len >= 20 && level == ws::IPPROTO_UDP && ty == ws::UDP_COALESCED_INFO;
        let seg = if coalesced && value > 0 { value as usize } else { n };
        Ok((n, seg))
    }

    /// The next datagram (or coalesced batch: bytes, segment size), or
    /// `Pending` (readiness armed) when none is queued.
    pub(crate) fn poll_recv(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<(usize, usize)>> {
        match self.try_recv(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            r => return Poll::Ready(r),
        }
        self.reg.poll_io(cx, Interest::READABLE, || self.try_recv(buf))
    }

    /// Send one datagram; `false` = the socket buffer is full (the
    /// datagram is dropped: QUIC treats it as lost).
    pub(crate) fn send(&self, datagram: &[u8]) -> io::Result<bool> {
        // SAFETY: `datagram` is readable for its length.
        let n = unsafe { ws::send(self.raw(), datagram.as_ptr(), datagram.len() as i32, 0) };
        if n == ws::SOCKET_ERROR {
            let e = last_error();
            // Over the local link's MTU (a PMTU probe; DF is set): lost.
            if e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(ws::WSAEMSGSIZE) {
                return Ok(false);
            }
            return Err(e);
        }
        Ok(true)
    }
}
