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

#[derive(Debug)]
pub(crate) struct Udp {
    reg: Registration,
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
        // Path MTU discovery is not done: datagrams stay at the QUIC
        // minimum, so fragmentation never helps; forbid it.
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
        let reg = Registration::new(owned, Interest::READ_WRITE)?;
        Ok(Self { reg })
    }

    fn as_raw(&self) -> ws::SOCKET {
        self.reg.as_raw_socket() as ws::SOCKET
    }

    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `buf` is writable for its length.
        let n = unsafe { ws::recv(self.as_raw(), buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n == ws::SOCKET_ERROR {
            Err(last_error())
        } else {
            Ok(n as usize)
        }
    }

    /// The next datagram, or `Pending` (readiness armed) when none is queued.
    pub(crate) fn poll_recv(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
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
        let n = unsafe { ws::send(self.as_raw(), datagram.as_ptr(), datagram.len() as i32, 0) };
        if n == ws::SOCKET_ERROR {
            let e = last_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(e);
        }
        Ok(true)
    }
}
