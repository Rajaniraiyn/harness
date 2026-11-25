//! Winsock on Thread Pool I/O. Every submitted operation owns its buffers until
//! completion. A datagram's WSAMSG, WSABUF, address and ancillary storage are all
//! fields of the boxed operation. Pointers are installed only after allocation.

use std::{
    io,
    mem::MaybeUninit,
    net::{SocketAddr, SocketAddrV6},
    os::windows::io::{AsRawHandle, AsRawSocket, FromRawSocket, OwnedSocket, RawHandle, RawSocket},
    ptr::{null, null_mut},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::Waker,
};

use bytes::{Bytes, BytesMut};
use rt::{Qos, iocp::Io};
use windows_sys::{
    Win32::{
        Networking::WinSock as ws,
        System::IO::{CancelIoEx, OVERLAPPED},
    },
    core::GUID,
};

use super::Signal;

pub(super) fn startup() -> io::Result<()> {
    static INIT: OnceLock<i32> = OnceLock::new();
    let code = *INIT.get_or_init(|| {
        let mut data = MaybeUninit::<ws::WSADATA>::uninit();
        // SAFETY: WSAStartup writes a WSADATA to the supplied output buffer.
        unsafe { ws::WSAStartup(0x0202, data.as_mut_ptr()) }
    });
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

fn last_error() -> io::Error {
    // SAFETY: reads this thread's Winsock error.
    io::Error::from_raw_os_error(unsafe { ws::WSAGetLastError() })
}

fn started(code: i32) -> io::Result<()> {
    if code == 0 {
        return Ok(());
    }
    let error = last_error();
    if error.raw_os_error() == Some(ws::WSA_IO_PENDING) {
        Ok(())
    } else {
        Err(error)
    }
}

#[derive(Debug)]
struct Socket(OwnedSocket);

impl Socket {
    fn raw(&self) -> ws::SOCKET {
        self.0.as_raw_socket() as usize
    }

    fn bound(addr: SocketAddr, ty: i32, proto: i32) -> io::Result<Self> {
        startup()?;
        let (address, len) = sockaddr(addr);
        let family = if addr.is_ipv4() {
            ws::AF_INET
        } else {
            ws::AF_INET6
        };
        // SAFETY: null protocol info selects the provider for these valid parameters.
        let raw = unsafe {
            ws::WSASocketW(
                i32::from(family),
                ty,
                proto,
                null(),
                0,
                ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if raw == ws::INVALID_SOCKET {
            return Err(last_error());
        }
        // SAFETY: WSASocketW returned a new socket, now owned by this wrapper.
        let socket = Self(unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) });
        // SAFETY: address is a valid sockaddr of the indicated family and length.
        if unsafe { ws::bind(raw, (&raw const address).cast(), len) } != 0 {
            return Err(last_error());
        }
        Ok(socket)
    }

    unsafe fn extension<F: Copy + Default>(&self, id: &GUID) -> io::Result<F> {
        let mut extension = F::default();
        let mut written = 0;
        // SAFETY: the caller pairs the GUID with its function-pointer type. The
        // input, output and byte count stay live through this synchronous call.
        let code = unsafe {
            ws::WSAIoctl(
                self.raw(),
                ws::SIO_GET_EXTENSION_FUNCTION_POINTER,
                std::ptr::from_ref(id).cast(),
                16,
                (&raw mut extension).cast(),
                u32::try_from(size_of::<F>()).unwrap_or(0),
                &raw mut written,
                null_mut(),
                None,
            )
        };
        if code == 0 {
            Ok(extension)
        } else {
            Err(last_error())
        }
    }
}

impl AsRawHandle for Socket {
    fn as_raw_handle(&self) -> RawHandle {
        self.raw() as RawHandle
    }
}

pub(super) type ResultSlot = Arc<Signal<io::Result<Done>>>;
type Port = Io<Socket, Op>;

struct Op {
    // An in-flight operation keeps the port alive. Link::drop signals cancellation
    // immediately. The final completion then releases the port inside rt's callback,
    // where rt defers the callback fence.
    port: Arc<Port>,
    result: ResultSlot,
    kind: Operation,
}

enum Operation {
    Connect { addr: ws::SOCKADDR_INET, len: i32 },
    Readable { flags: u32 },
    Send(Bytes),
    // Boxed: a datagram's address and control storage would otherwise size every TCP operation.
    RecvMsg(Box<Datagram<BytesMut>>),
}

#[repr(align(8))]
struct Control([u8; 256]);

struct Datagram<B> {
    data: B,
    addr: ws::SOCKADDR_STORAGE,
    control: Control,
    buf: ws::WSABUF,
    msg: ws::WSAMSG,
}

// SAFETY: before submission pointers are null. Once set they point into the
// boxed operation or its owned buffers; the OS stops using them before it returns.
unsafe impl Send for Operation {}

impl<B> Datagram<B> {
    fn new(data: B) -> Self {
        Self {
            data,
            addr: ws::SOCKADDR_STORAGE::default(),
            control: Control([0; 256]),
            buf: ws::WSABUF::default(),
            msg: ws::WSAMSG::default(),
        }
    }

    fn prepare(&mut self, buf: ws::WSABUF, name_len: i32, control_len: usize) {
        self.buf = buf;
        self.msg = ws::WSAMSG {
            name: if name_len == 0 {
                null_mut()
            } else {
                (&raw mut self.addr).cast()
            },
            namelen: name_len,
            lpBuffers: &raw mut self.buf,
            dwBufferCount: 1,
            Control: if control_len == 0 {
                ws::WSABUF::default()
            } else {
                buffer(self.control.0.as_mut_ptr(), control_len)
            },
            dwFlags: 0,
        };
    }
}

fn buffer(ptr: *mut u8, len: usize) -> ws::WSABUF {
    ws::WSABUF {
        len: u32::try_from(len).unwrap_or(u32::MAX),
        buf: ptr,
    }
}

/// The result of one TCP or datagram operation.
#[derive(Debug)]
pub(super) enum Done {
    Connected,
    Readable,
    Written(usize),
    Datagram {
        data: BytesMut,
        peer: SocketAddr,
        control: Bytes,
    },
}

fn finish(port: &Port, op: Operation, count: usize) -> io::Result<Done> {
    Ok(match op {
        Operation::Connect { .. } => {
            // SAFETY: ConnectEx completed; this socket option takes a null pointer and no data.
            let rc = unsafe {
                ws::setsockopt(
                    port.get().raw(),
                    ws::SOL_SOCKET,
                    ws::SO_UPDATE_CONNECT_CONTEXT,
                    null(),
                    0,
                )
            };
            if rc != 0 {
                return Err(last_error());
            }
            Done::Connected
        }
        Operation::Readable { .. } => Done::Readable,
        Operation::Send(_) => Done::Written(count),
        Operation::RecvMsg(mut d) => {
            // SAFETY: Winsock filled the sockaddr, within the storage passed to WSARecvMsg.
            let peer = unsafe {
                from_sockaddr(
                    (&raw const d.addr).cast(),
                    usize::try_from(d.msg.namelen)
                        .unwrap_or(0)
                        .min(size_of_val(&d.addr)),
                )
            }
            .ok_or(io::ErrorKind::InvalidData)?;
            let control_len = (d.msg.Control.len as usize).min(d.control.0.len());
            set_received_len(&mut d.data, count)?;
            Done::Datagram {
                data: d.data,
                peer,
                control: Bytes::copy_from_slice(&d.control.0[..control_len]),
            }
        }
    })
}

fn set_received_len(data: &mut BytesMut, count: usize) -> io::Result<()> {
    if count > data.capacity() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // SAFETY: a successful read initialized this prefix of the offered capacity.
    unsafe { data.set_len(count) };
    Ok(())
}

/// Owns a bound, completion-driven socket. Dropping it requests cancellation.
#[derive(Debug)]
pub(super) struct Link(Arc<Port>, Abort);

#[derive(Clone, Debug, Default)]
pub(super) struct Abort {
    port: Weak<Port>,
    cancelled: Arc<AtomicBool>,
}

impl Abort {
    #[cfg(test)]
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(port) = self.port.upgrade() {
            abort_port(&port);
        }
    }
}

fn abort_port(port: &Port) {
    // SAFETY: the port owns the socket; a null OVERLAPPED cancels its operations.
    unsafe { CancelIoEx(port.get().as_raw_handle(), null()) };
}

impl Drop for Link {
    fn drop(&mut self) {
        self.1.cancel();
    }
}

impl Link {
    fn new(socket: Socket, qos: Qos) -> io::Result<Self> {
        let port = Io::new(socket, qos, |completion: rt::iocp::Completion<Op>| {
            let Op { port, result, kind } = completion.state;
            let value = completion
                .result
                .and_then(|count| finish(&port, kind, count));
            result.finish(value);
        })?;
        let port = Arc::new(port);
        let abort = Abort {
            port: Arc::downgrade(&port),
            cancelled: Arc::default(),
        };
        Ok(Self(port, abort))
    }

    pub(super) fn abort_handle(&self) -> Abort {
        self.1.clone()
    }

    fn submit(
        &self,
        kind: Operation,
        wake: &Waker,
        start: impl FnOnce(ws::SOCKET, *mut OVERLAPPED, &mut Operation) -> io::Result<()>,
    ) -> io::Result<ResultSlot> {
        if self.1.cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let result = Arc::new(Signal::default());
        result.watch(wake);
        let op = Op {
            port: Arc::clone(&self.0),
            result: Arc::clone(&result),
            kind,
        };
        let raw = self.0.get().raw();
        // SAFETY: each starter passes only the provided OVERLAPPED and buffers
        // owned by kind to one socket operation. Starters do not panic.
        unsafe { self.0.submit(op, |ov, op| start(raw, ov, &mut op.kind)) }?;
        if self.1.cancelled.load(Ordering::Acquire) {
            abort_port(&self.0);
        }
        Ok(result)
    }

    pub(super) fn connect(
        addr: SocketAddr,
        qos: Qos,
        wake: &Waker,
    ) -> io::Result<(Self, ResultSlot)> {
        let bind = if addr.is_ipv4() {
            SocketAddr::from(([0; 4], 0))
        } else {
            SocketAddr::from(([0; 16], 0))
        };
        let socket = Socket::bound(bind, ws::SOCK_STREAM, ws::IPPROTO_TCP)?;
        let one = 1_i32;
        // SAFETY: TCP_NODELAY reads a four-byte integer from a valid socket.
        unsafe {
            ws::setsockopt(
                socket.raw(),
                ws::IPPROTO_TCP,
                ws::TCP_NODELAY,
                (&raw const one).cast(),
                4,
            )
        };
        let mut nonblocking = 1;
        // SAFETY: FIONBIO reads a u32 flag and this socket is live. Overlapped operations
        // are unaffected; it only makes the plain `recv` and `send` of `try_recv` and
        // `try_send` return at once.
        if unsafe { ws::ioctlsocket(socket.raw(), ws::FIONBIO, &raw mut nonblocking) } != 0 {
            return Err(last_error());
        }
        // SAFETY: this GUID identifies the ConnectEx function with this type.
        let connect: ws::LPFN_CONNECTEX = unsafe { socket.extension(&ws::WSAID_CONNECTEX) }?;
        let connect = connect.ok_or(io::ErrorKind::Unsupported)?;
        let link = Self::new(socket, qos)?;
        let (addr, len) = sockaddr(addr);
        let done = link.submit(Operation::Connect { addr, len }, wake, |raw, ov, op| {
            let Operation::Connect { addr, len } = op else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            // SAFETY: the bound socket and address storage remain live through completion.
            let done = unsafe {
                connect(
                    raw,
                    std::ptr::from_ref(addr).cast(),
                    *len,
                    null(),
                    0,
                    null_mut(),
                    ov,
                )
            };
            if done == 0 {
                started(ws::SOCKET_ERROR)
            } else {
                Ok(())
            }
        })?;
        Ok((link, done))
    }

    /// Completes when the socket turns readable, or fails: a zero-byte overlapped receive,
    /// which pins no buffer and consumes nothing. Pair it with [`Self::try_recv`].
    pub(super) fn readable(&self, wake: &Waker) -> io::Result<ResultSlot> {
        self.submit(Operation::Readable { flags: 0 }, wake, |raw, ov, op| {
            let Operation::Readable { flags } = op else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let buf = buffer(null_mut(), 0);
            // SAFETY: WSARecv captures the empty WSABUF before returning; the flags remain
            // owned by the op until completion.
            started(unsafe { ws::WSARecv(raw, &raw const buf, 1, null_mut(), flags, ov, None) })
        })
    }

    /// Reads what the socket already holds into the spare capacity of `data`, at most `max`
    /// bytes, without an overlapped operation: no completion, no wake. `WouldBlock` when the
    /// socket has nothing; 0 is the peer's FIN.
    pub(super) fn try_recv(&self, data: &mut BytesMut, max: usize) -> io::Result<usize> {
        if self.1.cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let spare = data.spare_capacity_mut();
        let len = spare.len().min(max).min(i32::MAX as usize);
        // SAFETY: the socket writes at most len bytes into the spare capacity.
        let count =
            unsafe { ws::recv(self.0.get().raw(), spare.as_mut_ptr().cast(), len as i32, 0) };
        if count == ws::SOCKET_ERROR {
            return Err(last_error());
        }
        // SAFETY: recv initialized the first count bytes of the spare capacity.
        unsafe { data.set_len(data.len() + count as usize) };
        Ok(count as usize)
    }

    /// Sends the prefix of `data` the socket takes right now, without an overlapped
    /// operation. `WouldBlock` when its buffer is full.
    ///
    /// Call it only with no overlapped send pending on this link, or the bytes would
    /// interleave.
    pub(super) fn try_send(&self, data: &[u8]) -> io::Result<usize> {
        if self.1.cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let len = data.len().min(i32::MAX as usize);
        // SAFETY: the socket reads at most len bytes of data during the call.
        let count = unsafe { ws::send(self.0.get().raw(), data.as_ptr(), len as i32, 0) };
        if count == ws::SOCKET_ERROR {
            return Err(last_error());
        }
        Ok(count as usize)
    }

    pub(super) fn send(&self, data: Bytes, wake: &Waker) -> io::Result<ResultSlot> {
        self.submit(Operation::Send(data), wake, |raw, ov, op| {
            let Operation::Send(data) = op else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let buf = buffer(data.as_ptr().cast_mut(), data.len());
            // SAFETY: WSASend captures the descriptor; the read-only data outlives it.
            started(unsafe { ws::WSASend(raw, &raw const buf, 1, null_mut(), 0, ov, None) })
        })
    }

    pub(super) fn udp(addr: SocketAddr, qos: Qos) -> io::Result<Self> {
        Self::new(Socket::bound(addr, ws::SOCK_DGRAM, ws::IPPROTO_UDP)?, qos)
    }

    /// Connects an overlapped UDP socket and enables available offloads.
    pub(super) fn quic_udp(peer: SocketAddr, qos: Qos) -> io::Result<(Self, bool)> {
        let bind = if peer.is_ipv4() {
            SocketAddr::from(([0; 4], 0))
        } else {
            SocketAddr::from(([0; 16], 0))
        };
        let link = Self::udp(bind, qos)?;
        let raw = link.0.get().raw();
        let (address, len) = sockaddr(peer);
        // SAFETY: the address is readable for len bytes and UDP connect only sets the peer.
        if unsafe { ws::connect(raw, (&raw const address).cast(), len) } != 0 {
            return Err(last_error());
        }
        let mut nonblocking = 1;
        // SAFETY: FIONBIO reads a u32 flag and this socket is live.
        if unsafe { ws::ioctlsocket(raw, ws::FIONBIO, &raw mut nonblocking) } != 0 {
            return Err(last_error());
        }
        let (level, option) = if peer.is_ipv4() {
            (ws::IPPROTO_IP, ws::IP_DONTFRAGMENT)
        } else {
            (ws::IPPROTO_IPV6, ws::IPV6_DONTFRAG)
        };
        let one = 1_u32;
        // SAFETY: both DONTFRAG variants take a four-byte boolean.
        unsafe { ws::setsockopt(raw, level, option, (&raw const one).cast(), 4) };
        let max = 65_000_u32;
        // SAFETY: this UDP option takes a four-byte receive coalescing limit.
        unsafe {
            ws::setsockopt(
                raw,
                ws::IPPROTO_UDP,
                ws::UDP_RECV_MAX_COALESCED_SIZE,
                (&raw const max).cast(),
                4,
            )
        };
        let mut segment = 0_u32;
        let mut length = 4_i32;
        // SAFETY: this UDP option writes at most length bytes to segment.
        let offload = unsafe {
            ws::getsockopt(
                raw,
                ws::IPPROTO_UDP,
                ws::UDP_SEND_MSG_SIZE,
                (&raw mut segment).cast(),
                &raw mut length,
            )
        } == 0;
        Ok((link, offload))
    }

    /// Resolves the receive extension once for this socket's provider.
    pub(super) fn recv_msg_fn(&self) -> io::Result<ws::LPFN_WSARECVMSG> {
        // SAFETY: this GUID identifies the WSARecvMsg function with this type.
        let recv: ws::LPFN_WSARECVMSG = unsafe { self.0.get().extension(&ws::WSAID_WSARECVMSG) }?;
        recv.ok_or(io::ErrorKind::Unsupported)?;
        Ok(recv)
    }

    /// Posts the receive that wakes QUIC when the socket has new data.
    pub(super) fn post_datagram(
        &self,
        recv: ws::LPFN_WSARECVMSG,
        data: BytesMut,
        wake: &Waker,
    ) -> io::Result<ResultSlot> {
        let recv = recv.ok_or(io::ErrorKind::Unsupported)?;
        let datagram = Box::new(Datagram::new(data));
        self.submit(Operation::RecvMsg(datagram), wake, |raw, ov, op| {
            let Operation::RecvMsg(d) = op else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let buf = buffer(d.data.as_mut_ptr(), d.data.capacity());
            d.prepare(buf, SOCKADDR_STORAGE_LEN, d.control.0.len());
            // SAFETY: the message and every buffer it points to live in the boxed op.
            started(unsafe { recv(raw, &raw mut d.msg, null_mut(), ov, None) })
        })
    }

    /// Receives queued data and copies the returned ancillary bytes.
    pub(super) fn try_quic_receive(
        &self,
        recv: ws::LPFN_WSARECVMSG,
        data: &mut BytesMut,
        control: &mut [u8; 24],
    ) -> io::Result<usize> {
        let recv = recv.ok_or(io::ErrorKind::Unsupported)?;
        let raw = self.0.get().raw();
        let mut message = Datagram::new(());
        message.prepare(buffer(data.as_mut_ptr(), data.capacity()), 0, control.len());
        let mut count = 0;
        // SAFETY: the connected QUIC socket is nonblocking. The message and its buffers live through the call.
        if unsafe { recv(raw, &raw mut message.msg, &raw mut count, null_mut(), None) } != 0 {
            return Err(last_error());
        }
        set_received_len(data, count as usize)?;
        let len = (message.msg.Control.len as usize).min(control.len());
        control[..len].copy_from_slice(&message.control.0[..len]);
        Ok(len)
    }

    /// Sends one datagram or a run with UDP segmentation offload.
    pub(super) fn send_quic(&self, data: &[u8], segment: usize) -> io::Result<()> {
        let raw = self.0.get().raw();
        if data.len() <= segment {
            // SAFETY: the nonblocking socket reads data during the call.
            if unsafe { ws::send(raw, data.as_ptr(), data.len() as i32, 0) } == ws::SOCKET_ERROR {
                return Err(last_error());
            }
        } else {
            let mut msg = Datagram::new(());
            msg.control.0[..8].copy_from_slice(&20u64.to_ne_bytes());
            msg.control.0[8..12].copy_from_slice(&ws::IPPROTO_UDP.to_ne_bytes());
            msg.control.0[12..16].copy_from_slice(&ws::UDP_SEND_MSG_SIZE.to_ne_bytes());
            msg.control.0[16..20].copy_from_slice(&(segment as u32).to_ne_bytes());
            msg.prepare(buffer(data.as_ptr().cast_mut(), data.len()), 0, 24);
            let mut count = 0;
            // SAFETY: the nonblocking socket reads the message and data during the call.
            if unsafe {
                ws::WSASendMsg(raw, &raw const msg.msg, 0, &raw mut count, null_mut(), None)
            } != 0
            {
                return Err(last_error());
            }
        }
        Ok(())
    }
}

const SOCKADDR_STORAGE_LEN: i32 = 128;

fn sockaddr(addr: SocketAddr) -> (ws::SOCKADDR_INET, i32) {
    match addr {
        SocketAddr::V4(a) => {
            let address = ws::SOCKADDR_IN {
                sin_family: ws::AF_INET,
                sin_port: a.port().to_be(),
                sin_addr: ws::IN_ADDR {
                    S_un: ws::IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(a.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            };
            (ws::SOCKADDR_INET { Ipv4: address }, 16)
        }
        SocketAddr::V6(a) => {
            let address = ws::SOCKADDR_IN6 {
                sin6_family: ws::AF_INET6,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo().to_be(),
                sin6_addr: ws::IN6_ADDR {
                    u: ws::IN6_ADDR_0 {
                        Byte: a.ip().octets(),
                    },
                },
                Anonymous: ws::SOCKADDR_IN6_0 {
                    sin6_scope_id: a.scope_id(),
                },
            };
            (ws::SOCKADDR_INET { Ipv6: address }, 28)
        }
    }
}

/// # Safety
/// A non-null address must point to at least len readable bytes.
pub(super) unsafe fn from_sockaddr(sa: *const ws::SOCKADDR, len: usize) -> Option<SocketAddr> {
    if sa.is_null() || len < size_of::<ws::SOCKADDR_IN>() {
        return None;
    }
    // SAFETY: the first two bytes of every valid sockaddr encode its family.
    let family = unsafe { sa.cast::<ws::ADDRESS_FAMILY>().read_unaligned() };
    match family {
        ws::AF_INET => {
            // SAFETY: the supplied length covers this IPv4 address.
            let a = unsafe { sa.cast::<ws::SOCKADDR_IN>().read_unaligned() };
            // SAFETY: S_addr spans the IPv4 address union.
            let ip = unsafe { a.sin_addr.S_un.S_addr }.to_ne_bytes();
            Some(SocketAddr::from((ip, u16::from_be(a.sin_port))))
        }
        ws::AF_INET6 if len >= size_of::<ws::SOCKADDR_IN6>() => {
            // SAFETY: the length check covers this IPv6 address.
            let a = unsafe { sa.cast::<ws::SOCKADDR_IN6>().read_unaligned() };
            // SAFETY: Byte spans the IPv6 address union.
            let ip = unsafe { a.sin6_addr.u.Byte }.into();
            // SAFETY: sin6_scope_id spans the scope union.
            let scope = unsafe { a.Anonymous.sin6_scope_id };
            Some(SocketAddr::V6(SocketAddrV6::new(
                ip,
                u16::from_be(a.sin6_port),
                u32::from_be(a.sin6_flowinfo),
                scope,
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::{Ipv4Addr, TcpListener, UdpSocket},
        task::{Context, Poll, Waker},
        time::Duration,
    };

    use super::*;

    #[test]
    fn datagrams_own_their_buffers_and_peer() {
        rt::block_on(async {
            let other = UdpSocket::bind("127.0.0.1:0").unwrap();
            other
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let peer = other.local_addr().unwrap();
            let (link, _) = Link::quic_udp(peer, Qos::Default).unwrap();
            let recv = link.recv_msg_fn().unwrap();
            let mut scratch = BytesMut::with_capacity(64);
            assert_eq!(
                link.try_quic_receive(recv, &mut scratch, &mut [0; 24])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock,
            );
            link.send_quic(b"overlapped", 10).unwrap();
            let mut data = [0; 64];
            let (len, local) = other.recv_from(&mut data).unwrap();
            assert_eq!(&data[..len], b"overlapped");

            let one = 1_i32;
            // SAFETY: IP_PKTINFO reads a four-byte BOOL from a live UDP socket.
            let rc = unsafe {
                ws::setsockopt(
                    link.0.get().raw(),
                    ws::IPPROTO_IP,
                    ws::IP_PKTINFO,
                    (&raw const one).cast(),
                    4,
                )
            };
            assert_eq!(rc, 0, "enable packet info");
            let received = link
                .post_datagram(recv, BytesMut::with_capacity(64), Waker::noop())
                .expect("submit WSARecvMsg");
            other.send_to(b"reply", local).unwrap();
            let Done::Datagram {
                data,
                peer: source,
                control,
            } = received.wait().await.unwrap()
            else {
                panic!("expected a datagram");
            };
            assert_eq!(source, peer);
            assert_eq!(data, b"reply"[..]);
            assert!(
                !control.is_empty(),
                "Windows returned the packet information"
            );

            let dropped = link
                .post_datagram(recv, BytesMut::with_capacity(64), Waker::noop())
                .expect("submit receive to cancel");
            drop(link);
            let cancelled = dropped.wait().await.unwrap_err();
            assert_eq!(cancelled.raw_os_error(), Some(ws::WSA_OPERATION_ABORTED));
        });
    }
    /// Readiness is a zero-byte receive; the bytes come from the plain `recv` behind it.
    #[test]
    fn readable_then_try_recv_reads_what_arrived() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        rt::block_on(async {
            let (link, connected) =
                Link::connect(listener.local_addr().unwrap(), Qos::Default, Waker::noop()).unwrap();
            assert!(matches!(connected.wait().await.unwrap(), Done::Connected));
            let (mut peer, _) = listener.accept().unwrap();
            let mut data = BytesMut::with_capacity(64);
            assert_eq!(
                link.try_recv(&mut data, 64).unwrap_err().kind(),
                io::ErrorKind::WouldBlock,
                "nothing sent yet"
            );
            let ready = link.readable(Waker::noop()).unwrap();
            peer.write_all(b"hello").unwrap();
            assert!(matches!(ready.wait().await.unwrap(), Done::Readable));
            assert_eq!(link.try_recv(&mut data, 3).unwrap(), 3, "capped by max");
            assert_eq!(link.try_recv(&mut data, 64).unwrap(), 2);
            assert_eq!(data, b"hello"[..]);
            drop(peer);
            let ready = link.readable(Waker::noop()).unwrap();
            assert!(matches!(ready.wait().await.unwrap(), Done::Readable));
            assert_eq!(link.try_recv(&mut data, 64).unwrap(), 0, "the peer's FIN");
        });
    }

    #[test]
    fn try_send_takes_a_prefix_without_a_completion() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        rt::block_on(async {
            let (link, connected) =
                Link::connect(listener.local_addr().unwrap(), Qos::Default, Waker::noop()).unwrap();
            assert!(matches!(connected.wait().await.unwrap(), Done::Connected));
            let (mut peer, _) = listener.accept().unwrap();
            assert_eq!(link.try_send(b"ping").unwrap(), 4);
            let mut got = [0; 4];
            peer.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            // A peer that never reads fills the buffers: the send then reports WouldBlock.
            let block = vec![0; 64 * 1024];
            let blocked = loop {
                match link.try_send(&block) {
                    Ok(_) => {}
                    Err(error) => break error,
                }
            };
            assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
        });
    }

    #[test]
    fn zero_byte_receive_marks_peer_shutdown() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        rt::block_on(async {
            let (link, connected) =
                Link::connect(listener.local_addr().unwrap(), Qos::Default, Waker::noop()).unwrap();
            assert!(matches!(connected.wait().await.unwrap(), Done::Connected));
            let (peer, _) = listener.accept().unwrap();
            let probe = link.readable(Waker::noop()).unwrap();
            assert!(matches!(
                probe.poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            drop(peer);
            assert!(matches!(probe.wait().await.unwrap(), Done::Readable));
        });
    }
}
