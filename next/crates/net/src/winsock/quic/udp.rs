//! UDP completion submission and Winsock segmentation metadata.

use std::{io, net::SocketAddr, task::Waker};

use bytes::BytesMut;
use windows_sys::Win32::Networking::WinSock as ws;

use super::super::socket::{Link, ResultSlot};

pub(super) const MAX_COALESCED: usize = 65_000;

#[derive(Debug)]
pub(super) struct Udp {
    link: Link,
    peer: SocketAddr,
    recv: ws::LPFN_WSARECVMSG,
    offload: bool,
}

impl Udp {
    pub(super) fn connect(peer: SocketAddr, qos: rt::Qos) -> io::Result<Self> {
        let (link, offload) = Link::quic_udp(peer, qos)?;
        let recv = link.recv_msg_fn()?;
        Ok(Self {
            link,
            peer,
            recv,
            offload,
        })
    }

    pub(super) fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub(super) fn recv(&self, data: BytesMut, waker: &Waker) -> io::Result<ResultSlot> {
        self.link.post_datagram(self.recv, data, waker)
    }

    pub(super) fn try_recv(&self, data: &mut BytesMut) -> io::Result<usize> {
        let mut control = [0; 24];
        let len = self.link.try_quic_receive(self.recv, data, &mut control)?;
        Ok(segment_size(&control[..len], data.len()))
    }

    /// Sends a run of equal-sized datagrams with an optional shorter last datagram.
    /// QUIC loss recovery handles a full socket buffer or a datagram over the MTU.
    pub(super) fn send(&mut self, data: &[u8], segment: usize) -> io::Result<()> {
        if data.len() > segment && self.offload {
            match self.link.send_quic(data, segment) {
                Err(err)
                    if matches!(err.raw_os_error(), Some(ws::WSAEINVAL | ws::WSAEOPNOTSUPP)) =>
                {
                    self.offload = false;
                }
                result => return result.or_else(drop_lost),
            }
        }
        for packet in data.chunks(segment) {
            if let Err(err) = self.link.send_quic(packet, segment) {
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                drop_lost(err)?;
            }
        }
        Ok(())
    }
}

pub(super) fn lost(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(ws::WSAEMSGSIZE | ws::WSAECONNRESET | ws::WSAENETRESET)
    )
}

fn drop_lost(err: io::Error) -> io::Result<()> {
    if lost(&err) || err.kind() == io::ErrorKind::WouldBlock {
        Ok(())
    } else {
        Err(err)
    }
}

pub(super) fn segment_size(mut control: &[u8], count: usize) -> usize {
    while let Some(header) = control.first_chunk::<16>() {
        let len = usize::from_ne_bytes(header[..8].try_into().unwrap_or_default());
        let level = i32::from_ne_bytes(header[8..12].try_into().unwrap_or_default());
        let kind = u32::from_ne_bytes(header[12..16].try_into().unwrap_or_default());
        let Some(payload) = control.get(16..len) else {
            break;
        };
        if level == ws::IPPROTO_UDP
            && kind == ws::UDP_COALESCED_INFO
            && let Some(bytes) = payload.first_chunk::<4>()
        {
            let segment = u32::from_ne_bytes(*bytes) as usize;
            if (1..=count).contains(&segment) {
                return segment;
            }
        }
        let Some(rest) = len.checked_add(7).and_then(|n| control.get((n & !7)..)) else {
            break;
        };
        control = rest;
    }
    count.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::UdpSocket, time::Duration};

    #[test]
    fn sending_a_run_preserves_datagram_boundaries() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut udp = Udp::connect(peer.local_addr().unwrap(), rt::Qos::Default).unwrap();
        let data = [3; 1900];
        udp.send(&data, 1200).unwrap();

        let mut packet = [0; 1900];
        assert_eq!(peer.recv(&mut packet).unwrap(), 1200);
        assert_eq!(&packet[..1200], &data[..1200]);
        assert_eq!(peer.recv(&mut packet).unwrap(), 700);
        assert_eq!(&packet[..700], &data[1200..]);
    }

    #[test]
    fn segment_metadata_is_bounded_by_message() {
        let mut control = [0; 24];
        control[0..8].copy_from_slice(&20u64.to_ne_bytes());
        control[8..12].copy_from_slice(&ws::IPPROTO_UDP.to_ne_bytes());
        control[12..16].copy_from_slice(&ws::UDP_COALESCED_INFO.to_ne_bytes());
        control[16..20].copy_from_slice(&1200u32.to_ne_bytes());
        assert_eq!(segment_size(&control, 3600), 1200);
        assert_eq!(segment_size(&control, 1199), 1199);
        assert_eq!(segment_size(&control[..19], 3600), 3600);
        assert_eq!(segment_size(&[], 0), 1);
    }
}
