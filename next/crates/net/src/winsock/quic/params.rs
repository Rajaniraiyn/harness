//! Transport parameters (RFC 9000 §18).

use super::packet::{Reader, put_varint, varint_len};

/// The server's transport parameters we act on (defaults per §18.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub(crate) original_dcid: Option<Vec<u8>>,
    pub(crate) initial_scid: Option<Vec<u8>>,
    pub(crate) retry_scid: Option<Vec<u8>>,
    /// For the handshake's connection ID (sequence 0).
    pub(crate) stateless_reset_token: Option<[u8; 16]>,
    pub(crate) idle_ms: u64,
    pub(crate) max_udp_payload: u64,
    pub(crate) max_data: u64,
    /// Limit on streams we open (their `bidi_remote`).
    pub(crate) max_stream_data_bidi_remote: u64,
    pub(crate) max_stream_data_uni: u64,
    pub(crate) max_streams_bidi: u64,
    pub(crate) max_streams_uni: u64,
    pub(crate) ack_delay_exponent: u64,
    pub(crate) max_ack_delay_ms: u64,
    /// `min_ack_delay` (µs): the server takes `ACK_FREQUENCY` frames
    /// (draft-ietf-quic-ack-frequency).
    pub(crate) min_ack_delay_us: Option<u64>,
}

impl Default for Peer {
    fn default() -> Self {
        Self {
            original_dcid: None,
            initial_scid: None,
            retry_scid: None,
            stateless_reset_token: None,
            idle_ms: 0,
            max_udp_payload: 65_527,
            max_data: 0,
            max_stream_data_bidi_remote: 0,
            max_stream_data_uni: 0,
            max_streams_bidi: 0,
            max_streams_uni: 0,
            ack_delay_exponent: 3,
            max_ack_delay_ms: 25,
            min_ack_delay_us: None,
        }
    }
}

/// Parse the server's parameters; `None` = `TRANSPORT_PARAMETER_ERROR`.
pub(crate) fn parse(b: &[u8]) -> Option<Peer> {
    let mut p = Peer::default();
    let mut r = Reader::new(b);
    // Each known parameter at most once (RFC 9000 §7.4).
    let mut seen = 0u32;
    while r.left() > 0 {
        let id = r.varint()?;
        let len = usize::try_from(r.varint()?).ok()?;
        let val = r.bytes(len)?;
        if id < 32 {
            if seen & (1 << id) != 0 {
                return None;
            }
            seen |= 1 << id;
        }
        // An integer parameter is exactly one varint.
        let int = || {
            let mut r = Reader::new(val);
            r.varint().filter(|_| r.left() == 0)
        };
        let cid = || (val.len() <= 20).then(|| val.to_vec());
        // A stream count above 2^60 could not be opened (§18.2).
        let streams = || int().filter(|&n| n <= 1 << 60);
        match id {
            0x00 => p.original_dcid = Some(cid()?),
            0x02 => p.stateless_reset_token = Some(val.try_into().ok()?),
            0x01 => p.idle_ms = int()?,
            0x03 => p.max_udp_payload = int()?,
            0x04 => p.max_data = int()?,
            0x06 => p.max_stream_data_bidi_remote = int()?,
            0x07 => p.max_stream_data_uni = int()?,
            0x08 => p.max_streams_bidi = streams()?,
            0x09 => p.max_streams_uni = streams()?,
            0x0a => p.ack_delay_exponent = int()?,
            0x0b => p.max_ack_delay_ms = int()?,
            0x0f => p.initial_scid = Some(cid()?),
            0x10 => p.retry_scid = Some(cid()?),
            MIN_ACK_DELAY if p.min_ack_delay_us.is_some() => return None,
            MIN_ACK_DELAY => p.min_ack_delay_us = Some(int()?),
            _ => {} // unknown / unused (incl. reserved greasing ids)
        }
    }
    // min_ack_delay above max_ack_delay is a TRANSPORT_PARAMETER_ERROR.
    let min_ok = p
        .min_ack_delay_us
        .is_none_or(|m| m <= p.max_ack_delay_ms.saturating_mul(1000));
    (p.max_udp_payload >= 1200
        && p.ack_delay_exponent <= 20
        && p.max_ack_delay_ms < 1 << 14
        && min_ok)
        .then_some(p)
}

/// `min_ack_delay` (draft-ietf-quic-ack-frequency's provisional id).
const MIN_ACK_DELAY: u64 = 0xff04_de1b;

/// The largest datagram we take (`max_udp_payload_size`): a 1500-byte
/// Ethernet MTU less IPv4 + UDP headers.
pub(crate) const MAX_UDP_PAYLOAD: u64 = 1472;

/// Our flow-control windows.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Local {
    pub(crate) idle_ms: u64,
    pub(crate) max_data: u64,
    pub(crate) stream_window: u64,
    pub(crate) max_streams_uni: u64,
}

fn put_int(out: &mut Vec<u8>, id: u64, v: u64) {
    put_varint(out, id);
    put_varint(out, varint_len(v) as u64);
    put_varint(out, v);
}

/// Encode a client's parameters (zero-length source connection ID).
pub(crate) fn encode(l: &Local) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    put_int(&mut out, 0x01, l.idle_ms);
    put_int(&mut out, 0x03, MAX_UDP_PAYLOAD);
    put_int(&mut out, 0x04, l.max_data);
    put_int(&mut out, 0x05, l.stream_window);
    put_int(&mut out, 0x06, l.stream_window);
    put_int(&mut out, 0x07, l.stream_window);
    put_int(&mut out, 0x09, l.max_streams_uni);
    // disable_active_migration: one connected socket, zero-length CID.
    put_varint(&mut out, 0x0c);
    put_varint(&mut out, 0);
    // initial_source_connection_id: empty.
    put_varint(&mut out, 0x0f);
    put_varint(&mut out, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random and mutated parameter blocks: parsed or rejected, no panic;
    /// what parses satisfies the §18.2 bounds.
    #[test]
    fn hostile_parameters() {
        let mut rng = super::super::fuzz::Rng(0x9e37_79b9_7f4a_7c15);
        let valid = encode(&Local {
            idle_ms: 30_000,
            max_data: 1 << 20,
            stream_window: 1 << 16,
            max_streams_uni: 3,
        });
        for i in 0..50_000 {
            let mut b = if i % 2 == 0 {
                valid.clone()
            } else {
                rng.some(60)
            };
            for _ in 0..rng.below(4) {
                if !b.is_empty() {
                    let at = rng.below(b.len() as u64) as usize;
                    b[at] = rng.next() as u8;
                }
            }
            if let Some(p) = parse(&b) {
                assert!(
                    p.max_udp_payload >= 1200 && p.ack_delay_exponent <= 20,
                    "bounds"
                );
                assert!(
                    p.original_dcid.as_ref().is_none_or(|c| c.len() <= 20),
                    "cid length"
                );
            }
        }
        let mut dup = Vec::new();
        put_int(&mut dup, 0x04, 1);
        put_int(&mut dup, 0x04, 2);
        assert!(parse(&dup).is_none(), "duplicate parameter");
    }

    #[test]
    fn parses_and_rejects() {
        let mut b = Vec::new();
        put_int(&mut b, 0x04, 1_000_000);
        put_int(&mut b, 0x08, 100);
        put_varint(&mut b, 0x0f);
        put_varint(&mut b, 2);
        b.extend_from_slice(&[9, 9]);
        put_int(&mut b, 0x1b2a, 5); // unknown
        let p = parse(&b).expect("valid");
        assert_eq!(p.max_data, 1_000_000, "max_data");
        assert_eq!(p.max_streams_bidi, 100, "streams");
        assert_eq!(p.initial_scid.as_deref(), Some(&[9u8, 9][..]), "scid");
        put_int(&mut b, 0x03, 1000);
        assert!(parse(&b).is_none(), "max_udp_payload < 1200");
        assert!(parse(&[0x04, 0x05, 0x01]).is_none(), "truncated");
        let one = |id: u64, v: u64| {
            let mut b = Vec::new();
            put_int(&mut b, id, v);
            b
        };
        assert!(parse(&one(0x08, 1 << 60)).is_some(), "2^60 streams");
        assert!(
            parse(&one(0x09, (1 << 60) + 1)).is_none(),
            "more than 2^60 streams"
        );
        let mut b = one(0x0b, (1 << 62) - 1);
        b.extend(one(MIN_ACK_DELAY, 1));
        assert!(
            parse(&b).is_none(),
            "huge max_ack_delay: rejected, no overflow"
        );
        let mut b = one(MIN_ACK_DELAY, 1);
        b.extend(one(MIN_ACK_DELAY, 1));
        assert!(parse(&b).is_none(), "duplicate min_ack_delay");
    }
}
