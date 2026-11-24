//! QUIC v1 wire format (RFC 9000 §16-17): variable-length integers, long /
//! short packet headers, packet-number encoding and header protection.

use super::crypto::{DirKeys, HeaderKey, PacketKey, SAMPLE, TAG};
use super::tls::Level;

pub(crate) const VERSION: u32 = 1;
/// Smallest datagram carrying a client Initial (RFC 9000 §14.1).
pub(crate) const MIN_INITIAL: usize = 1200;

/// Reads from a byte slice; every getter returns `None` past the end.
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }

    pub(crate) fn left(&self) -> usize {
        self.buf.len() - self.at
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        let b = *self.buf.get(self.at)?;
        self.at += 1;
        Some(b)
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.buf.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        let b = self.bytes(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A variable-length integer (RFC 9000 §16).
    pub(crate) fn varint(&mut self) -> Option<u64> {
        let first = self.u8()?;
        let len = 1usize << (first >> 6);
        let mut v = u64::from(first & 0x3f);
        for _ in 1..len {
            v = (v << 8) | u64::from(self.u8()?);
        }
        Some(v)
    }
}

/// Encoded length of varint `v`.
pub(crate) const fn varint_len(v: u64) -> usize {
    if v < 1 << 6 {
        1
    } else if v < 1 << 14 {
        2
    } else if v < 1 << 30 {
        4
    } else {
        8
    }
}

/// Append varint `v` (must be < 2^62).
pub(crate) fn put_varint(out: &mut Vec<u8>, v: u64) {
    match varint_len(v) {
        1 => out.push(v as u8),
        2 => out.extend_from_slice(&((v as u16) | 0x4000).to_be_bytes()),
        4 => out.extend_from_slice(&((v as u32) | 0x8000_0000).to_be_bytes()),
        _ => out.extend_from_slice(&(v | 0xc000_0000_0000_0000).to_be_bytes()),
    }
}

/// Write varint `v` in exactly 2 bytes at `at` (a reserved length field).
pub(crate) fn set_varint2(out: &mut [u8], at: usize, v: usize) {
    out[at..at + 2].copy_from_slice(&((v as u16) | 0x4000).to_be_bytes());
}

/// Long-header packet types (RFC 9000 §17.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LongType {
    Initial,
    ZeroRtt,
    Handshake,
    Retry,
}

/// A parsed (still protected) packet header.
#[derive(Debug)]
pub(crate) struct Header<'a> {
    /// `None` = short header (1-RTT).
    pub(crate) long: Option<LongType>,
    pub(crate) version: u32,
    pub(crate) dcid: &'a [u8],
    pub(crate) scid: &'a [u8],
    pub(crate) token: &'a [u8],
    /// Offset of the (protected) packet number.
    pub(crate) pn_at: usize,
    /// End of this packet within the datagram (long: by Length; short: the end).
    pub(crate) end: usize,
}

impl Header<'_> {
    pub(crate) fn level(&self) -> Option<Level> {
        match self.long {
            None => Some(Level::App),
            Some(LongType::Initial) => Some(Level::Initial),
            Some(LongType::Handshake) => Some(Level::Handshake),
            _ => None,
        }
    }
}

/// Parse the header of the packet at the start of `buf`. `dcid_len` is the
/// length of our connection IDs (short headers carry no length).
pub(crate) fn parse_header(buf: &[u8], dcid_len: usize) -> Option<Header<'_>> {
    let mut r = Reader::new(buf);
    let first = r.u8()?;
    if first & 0x80 == 0 {
        if first & 0x40 == 0 {
            return None; // the fixed bit (RFC 9000 §17.3.1)
        }
        let dcid = r.bytes(dcid_len)?;
        return Some(Header {
            long: None,
            version: VERSION,
            dcid,
            scid: &[],
            token: &[],
            pn_at: r.at,
            end: buf.len(),
        });
    }
    let version = r.u32()?;
    let dl = usize::from(r.u8()?);
    let dcid = r.bytes(dl)?;
    let sl = usize::from(r.u8()?);
    let scid = r.bytes(sl)?;
    if version == 0 {
        // Version Negotiation: the rest is the supported-versions list.
        return Some(Header {
            long: None,
            version,
            dcid,
            scid,
            token: r.bytes(r.left())?,
            pn_at: buf.len(),
            end: buf.len(),
        });
    }
    if first & 0x40 == 0 || dl > 20 || sl > 20 {
        return None; // fixed bit; v1 IDs are at most 20 bytes (§17.2)
    }
    let ty = match (first >> 4) & 3 {
        0 => LongType::Initial,
        1 => LongType::ZeroRtt,
        2 => LongType::Handshake,
        _ => LongType::Retry,
    };
    if ty == LongType::Retry {
        return Some(Header {
            long: Some(ty),
            version,
            dcid,
            scid,
            token: r.bytes(r.left())?,
            pn_at: buf.len(),
            end: buf.len(),
        });
    }
    let token = if ty == LongType::Initial {
        let n = usize::try_from(r.varint()?).ok()?;
        r.bytes(n)?
    } else {
        &[]
    };
    let len = usize::try_from(r.varint()?).ok()?;
    let pn_at = r.at;
    let end = pn_at.checked_add(len)?;
    (end <= buf.len()).then_some(Header {
        long: Some(ty),
        version,
        dcid,
        scid,
        token,
        pn_at,
        end,
    })
}

/// Reconstruct a full packet number from its truncated form (RFC 9000 A.3).
pub(crate) fn decode_pn(largest: Option<u64>, truncated: u64, bits: u32) -> u64 {
    let expected = largest.map_or(0, |l| l + 1);
    let win = 1u64 << bits;
    let half = win / 2;
    let mask = win - 1;
    let candidate = (expected & !mask) | truncated;
    if candidate + half <= expected && candidate < (1 << 62) - win {
        candidate + win
    } else if candidate > expected + half && candidate >= win {
        candidate - win
    } else {
        candidate
    }
}

/// The header-protection mask of the packet `buf` (exactly one packet)
/// whose packet number starts at `h_pn_at`; `None` if it is too short to
/// hold a sample.
pub(crate) fn header_mask(buf: &[u8], h_pn_at: usize, key: &HeaderKey) -> Option<[u8; 5]> {
    let sample_at = h_pn_at.checked_add(4)?;
    let sample: [u8; SAMPLE] = buf.get(sample_at..sample_at + SAMPLE)?.try_into().ok()?;
    key.mask(&sample).ok()
}

/// The first byte with its protected bits cleared by `mask`.
pub(crate) fn unmasked_first(first: u8, mask: [u8; 5]) -> u8 {
    let long = first & 0x80 != 0;
    first ^ (mask[0] & if long { 0x0f } else { 0x1f })
}

/// Remove header protection with `mask` ([`header_mask`], computed once
/// per packet) and open the payload in place with `key`: the packet
/// number and the plaintext's range in `buf`, or `None` if it fails
/// authentication.
pub(crate) fn open(
    buf: &mut [u8],
    h_pn_at: usize,
    mask: [u8; 5],
    key: &PacketKey,
    largest: Option<u64>,
) -> Option<(u64, std::ops::Range<usize>)> {
    let end = buf.len();
    buf[0] = unmasked_first(buf[0], mask);
    let pn_len = usize::from(buf[0] & 3) + 1;
    let mut truncated = 0u64;
    for i in 0..pn_len {
        buf[h_pn_at + i] ^= mask[1 + i];
        truncated = (truncated << 8) | u64::from(buf[h_pn_at + i]);
    }
    let pn = decode_pn(largest, truncated, (pn_len * 8) as u32);
    let (header, rest) = buf[..end].split_at_mut(h_pn_at + pn_len);
    let n = key.open(pn, header, rest)?;
    let start = h_pn_at + pn_len;
    Some((pn, start..start + n))
}

/// Bytes needed to encode `pn` given the largest acknowledged (RFC 9000 A.2).
pub(crate) fn pn_len(pn: u64, largest_acked: Option<u64>) -> usize {
    let range = largest_acked.map_or(pn + 1, |a| pn.saturating_sub(a)) * 2;
    if range < 1 << 8 {
        1
    } else if range < 1 << 16 {
        2
    } else if range < 1 << 24 {
        3
    } else {
        4
    }
}

/// Seal a packet in place. `out[start..end]` holds the header (with a
/// 2-byte Length field at `len_at` for long headers, else `None`), the
/// packet number at `pn_at` (length in the first byte's low bits), the
/// plaintext payload, and [`TAG`] placeholder bytes at the end. Fills
/// Length, encrypts, writes the tag and applies header protection. The
/// payload must be long enough to sample ([`min_payload`]).
pub(crate) fn seal(
    out: &mut [u8],
    start: usize,
    end: usize,
    len_at: Option<usize>,
    pn_at: usize,
    pn: u64,
    keys: &DirKeys,
) -> Result<(), crate::Error> {
    let pn_len = usize::from(out[start] & 3) + 1;
    if let Some(at) = len_at {
        set_varint2(out, at, end - pn_at);
    }
    let payload_at = pn_at + pn_len;
    let mut tag = [0u8; TAG];
    {
        let (header, payload) = out[start..end - TAG].split_at_mut(payload_at - start);
        keys.packet.seal(pn, header, payload, &mut tag)?;
    }
    out[end - TAG..end].copy_from_slice(&tag);
    let mut sample = [0u8; SAMPLE];
    sample.copy_from_slice(&out[pn_at + 4..pn_at + 4 + SAMPLE]);
    let mask = keys.header.mask(&sample)?;
    let long = out[start] & 0x80 != 0;
    out[start] ^= mask[0] & if long { 0x0f } else { 0x1f };
    for i in 0..pn_len {
        out[pn_at + i] ^= mask[1 + i];
    }
    Ok(())
}

/// Smallest plaintext payload (after a `pn_len`-byte packet number) that
/// leaves a header-protection sample: 4 bytes from the packet number's
/// start, 16 long, tag included.
pub(crate) const fn min_payload(pn_len: usize) -> usize {
    (4 + SAMPLE).saturating_sub(pn_len + TAG)
}

/// Write `pn`'s low `n` bytes.
pub(crate) fn put_pn(out: &mut Vec<u8>, pn: u64, n: usize) {
    out.extend_from_slice(&pn.to_be_bytes()[8 - n..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_roundtrip() {
        for v in [
            0,
            37,
            63,
            64,
            15_293,
            16_383,
            16_384,
            494_878_333,
            151_288_809_941_952_652,
        ] {
            let mut b = Vec::new();
            put_varint(&mut b, v);
            assert_eq!(b.len(), varint_len(v), "len of {v}");
            assert_eq!(Reader::new(&b).varint(), Some(v), "value {v}");
        }
        // RFC 9000 A.1 examples.
        assert_eq!(
            Reader::new(&[0xc2, 0x19, 0x7c, 0x5e, 0xff, 0x14, 0xe8, 0x8c]).varint(),
            Some(151_288_809_941_952_652),
            "8-byte"
        );
        assert_eq!(
            Reader::new(&[0x9d, 0x7f, 0x3e, 0x7d]).varint(),
            Some(494_878_333),
            "4-byte"
        );
        assert_eq!(Reader::new(&[0x7b, 0xbd]).varint(), Some(15_293), "2-byte");
    }

    /// Random bytes: headers stay inside the datagram, varints never
    /// read past it, packet-number decoding never overflows.
    #[test]
    fn hostile_headers_stay_in_bounds() {
        let mut rng = super::super::fuzz::Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..100_000 {
            let n = rng.below(80) as usize;
            let mut b = rng.bytes(n);
            if let Some(f) = b.first_mut() {
                *f |= 0x40;
            }
            if let Some(h) = parse_header(&b, rng.below(21) as usize) {
                assert!(h.pn_at <= h.end && h.end <= b.len(), "{h:?} in {}", b.len());
                assert!(h.dcid.len() <= 255 && h.scid.len() <= 255, "ids");
            }
            let mut r = Reader::new(&b);
            while r.varint().is_some() {}
            assert!(r.at <= b.len(), "reader past the end");
            let largest = (rng.next() >> 2).checked_sub(1);
            let bits = 8 * (1 + rng.below(4)) as u32;
            let pn = decode_pn(largest, rng.next() & ((1 << bits) - 1), bits);
            assert!(
                pn < 1 << 62 || largest.is_some_and(|l| l >= (1 << 62) - (1 << bits)),
                "pn {pn}"
            );
        }
    }

    #[test]
    fn packet_number_decoding() {
        // RFC 9000 A.3.
        assert_eq!(
            decode_pn(Some(0xa82f_30ea), 0x9b32, 16),
            0xa82f_9b32,
            "example"
        );
        assert_eq!(decode_pn(None, 0, 8), 0, "first");
        assert_eq!(decode_pn(Some(255), 0, 8), 256, "wrap");
        assert_eq!(pn_len(0x00ac_5c02, Some(0x00ab_e8b3)), 2, "A.2 example");
        assert_eq!(pn_len(0x00ac_e8fe, Some(0x00ab_e8b3)), 3, "A.2 example 2");
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Varints never read past their input and stay below 2^62.
    #[kani::proof]
    #[kani::unwind(9)]
    fn varint_total() {
        let b: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 8);
        let mut r = Reader::new(&b[..n]);
        if let Some(v) = r.varint() {
            assert!(v < 1 << 62 && r.at <= n);
        }
    }

    /// Any 24-byte datagram: a parsed header lies inside it.
    #[kani::proof]
    #[kani::unwind(25)]
    fn header_in_bounds() {
        let b: [u8; 24] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 24);
        if let Some(h) = parse_header(&b[..n], 0) {
            assert!(h.pn_at <= h.end && h.end <= n);
        }
    }

    /// Packet-number reconstruction never overflows.
    #[kani::proof]
    fn decode_pn_total() {
        let largest: Option<u64> = kani::any();
        kani::assume(largest.is_none_or(|l| l < 1 << 62));
        let bits: u32 = kani::any();
        kani::assume(bits == 8 || bits == 16 || bits == 24 || bits == 32);
        let t: u64 = kani::any();
        kani::assume(t < 1 << bits);
        let _ = decode_pn(largest, t, bits);
    }
}
