//! A connected, non-blocking UDP socket on `rt`'s reactor: one per QUIC
//! connection, so the kernel demultiplexes by 4-tuple and the client's
//! connection ID can be empty.

use std::io;
use std::net::SocketAddr;
use std::os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use rt::{Interest, Registration};
use windows_sys::Win32::Networking::WinSock as ws;

use super::super::tcp::{last_error, sockaddr, startup};

const _: () = assert!(size_of::<ws::CMSGHDR>() == 16, "the control-buffer layout `try_recv` reads");

/// Largest receive the stack may coalesce (URO) into one buffer, and the
/// largest run of datagrams handed to it in one send (USO).
pub(crate) const MAX_COALESCED: usize = 65_000;

#[derive(Debug)]
pub(crate) struct Udp {
    reg: Registration,
    /// Receive offload is on: receives go through `WSARecvMsg`, which
    /// reports the segment size of a coalesced batch.
    recvmsg: ws::LPFN_WSARECVMSG,
    /// Send offload: one send of equal-size datagrams back to back is
    /// split by the stack (`UDP_SEND_MSG_SIZE`). Cleared if a send refuses it.
    segments: AtomicBool,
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
        // An ICMP port unreachable or TTL exceeded must not surface as
        // WSAECONNRESET / WSAENETRESET on the next receive (QUIC treats it
        // as loss; the idle timer decides).
        for ioctl in [ws::SIO_UDP_CONNRESET, ws::SIO_UDP_NETRESET] {
            let off = 0u32;
            let mut ret = 0u32;
            // SAFETY: valid socket; the ioctl takes a 4-byte BOOL.
            unsafe {
                ws::WSAIoctl(
                    raw,
                    ioctl,
                    (&raw const off).cast(),
                    4,
                    null_mut(),
                    0,
                    &raw mut ret,
                    null_mut(),
                    None,
                )
            };
        }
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
        // UDP send offload (Windows 10 2004+): the option is readable
        // where the stack segments sends.
        let mut seg = 0u32;
        let mut seg_len = 4i32;
        // SAFETY: valid socket; a 4-byte DWORD option and its length.
        let uso = unsafe {
            ws::getsockopt(raw, ws::IPPROTO_UDP, ws::UDP_SEND_MSG_SIZE, (&raw mut seg).cast(), &raw mut seg_len)
        } == 0;
        let reg = Registration::new(owned, Interest::READ_WRITE)?;
        Ok(Self {
            reg,
            recvmsg,
            segments: AtomicBool::new(uso),
        })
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

    /// Send datagrams of `seg` bytes laid back to back in `run` (the last
    /// may be shorter; at most [`MAX_COALESCED`] bytes): one call where
    /// the stack segments sends, else one per datagram. A full socket
    /// buffer, or a datagram over the local link's MTU (a PMTU probe; DF
    /// is set), drops them: QUIC treats them as lost.
    pub(crate) fn send(&self, run: &[u8], seg: usize) -> io::Result<()> {
        if run.len() > seg && self.segments.load(Ordering::Relaxed) {
            match self.send_segmented(run, seg) {
                Err(e) if e.raw_os_error() == Some(ws::WSAEINVAL) || e.raw_os_error() == Some(ws::WSAEOPNOTSUPP) => {
                    self.segments.store(false, Ordering::Relaxed);
                }
                r => return dropped_ok(r),
            }
        }
        for d in run.chunks(seg.max(1)) {
            // SAFETY: `d` is readable for its length.
            if unsafe { ws::send(self.raw(), d.as_ptr(), d.len() as i32, 0) } == ws::SOCKET_ERROR {
                let e = last_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    return Ok(()); // the buffer is full: the rest are lost too
                }
                dropped_ok(Err(e))?;
            }
        }
        Ok(())
    }

    /// One `WSASendMsg` with `UDP_SEND_MSG_SIZE` = `seg`.
    fn send_segmented(&self, run: &[u8], seg: usize) -> io::Result<()> {
        let mut data = ws::WSABUF {
            len: run.len() as u32,
            buf: run.as_ptr().cast_mut(),
        };
        // CMSGHDR { cmsg_len: WSA_CMSG_LEN(4) = 20, IPPROTO_UDP,
        // UDP_SEND_MSG_SIZE } in words 0-1, the u32 segment size in word 2.
        let mut control = [
            20u64,
            u64::from(ws::IPPROTO_UDP as u32) | (u64::from(ws::UDP_SEND_MSG_SIZE as u32) << 32),
            seg as u64,
        ];
        let msg = ws::WSAMSG {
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
        // SAFETY: `msg` and the buffers it points at live across the call
        // (the stack only reads them); non-overlapped, so it completes (or
        // fails) before returning.
        if unsafe { ws::WSASendMsg(self.raw(), &raw const msg, 0, &raw mut n, null_mut(), None) } != 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

/// A send the socket could not take now (buffer full) or a datagram over
/// the link MTU is a lost packet, not an error.
fn dropped_ok(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() != io::ErrorKind::WouldBlock && e.raw_os_error() != Some(ws::WSAEMSGSIZE) => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::net::UdpSocket;
    use std::task::Poll;
    use std::time::Duration;

    use super::Udp;

    /// The next receive's result, or `None` once nothing arrives for 200 ms.
    fn next(sock: &Udp, buf: &mut [u8]) -> Option<std::io::Result<(usize, usize)>> {
        rt::run(async {
            let recv = poll_fn(|cx| sock.poll_recv(cx, buf));
            rt::timeout(Duration::from_millis(200), recv).await.ok()
        })
    }

    /// A datagram longer than the receive buffer is reported as cut (never
    /// as a datagram of its first bytes), and the next one arrives whole;
    /// an ICMP port unreachable about an earlier send is not an error.
    #[test]
    fn cut_datagrams_and_icmp_errors_are_loss() {
        let peer = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let sock = Udp::connect(&peer.local_addr().expect("addr")).expect("connect");
        sock.send(b"hi", 2).expect("send");
        let mut probe = [0u8; 8];
        let (_, from) = peer.recv_from(&mut probe).expect("recv");
        let mut buf = [0u8; 100];
        peer.send_to(&[7; 200], from).expect("long");
        peer.send_to(&[9; 50], from).expect("short");
        let cut = next(&sock, &mut buf).expect("a result").expect_err("cut");
        assert_eq!(cut.raw_os_error(), Some(super::ws::WSAEMSGSIZE), "{cut}");
        let (n, seg) = next(&sock, &mut buf).expect("a result").expect("datagram");
        assert_eq!((n, seg), (50, 50));
        assert!(buf[..n].iter().all(|&b| b == 9));
        // Nobody listens there any more: the stack gets a port unreachable.
        drop(peer);
        sock.send(b"gone", 4).expect("send");
        assert!(next(&sock, &mut buf).is_none(), "silence, not an error");
        assert!(matches!(
            rt::run(poll_fn(|cx| Poll::Ready(sock.poll_recv(cx, &mut buf)))),
            Poll::Pending
        ));
    }
}
