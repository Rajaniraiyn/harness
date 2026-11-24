//! UDP completion submission and Winsock segmentation metadata.

use std::{io, net::SocketAddr, task::Waker};

use bytes::Bytes;
use windows_sys::Win32::Networking::WinSock as ws;

use super::super::socket::{Link, ResultSlot};

pub(super) const MAX_COALESCED: usize = 65_000;

#[derive(Debug)]
pub(super) struct Udp {
    link: Link,
    peer: SocketAddr,
    offload: bool,
}

impl Udp {
    pub(super) fn connect(peer: SocketAddr, qos: rt::Qos) -> io::Result<Self> {
        let (link, offload) = Link::quic_udp(peer, qos)?;
        Ok(Self {
            link,
            peer,
            offload,
        })
    }

    pub(super) fn peer(&self) -> SocketAddr {
        self.peer
    }

    pub(super) fn recv(&self, waker: &Waker) -> io::Result<ResultSlot> {
        self.link.recv_msg(MAX_COALESCED, waker)
    }

    pub(super) fn send(
        &self,
        data: Bytes,
        segment: usize,
        waker: &Waker,
    ) -> io::Result<ResultSlot> {
        let mut control = [0; 24];
        let control = if data.len() > segment {
            control[0..8].copy_from_slice(&20u64.to_ne_bytes());
            control[8..12].copy_from_slice(&ws::IPPROTO_UDP.to_ne_bytes());
            control[12..16].copy_from_slice(&ws::UDP_SEND_MSG_SIZE.to_ne_bytes());
            control[16..20].copy_from_slice(&(segment as u32).to_ne_bytes());
            &control[..]
        } else {
            &[]
        };
        self.link.send_msg(None, data, control, waker)
    }

    pub(super) fn offload(&self) -> bool {
        self.offload
    }

    pub(super) fn disable_offload(&mut self) {
        self.offload = false;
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
