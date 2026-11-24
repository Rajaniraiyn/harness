//! QUIC v1 frames (RFC 9000 §19): a borrowing parser and the encoders the
//! client sends.

use super::packet::{Reader, put_varint, varint_len};

/// Transport error codes (RFC 9000 §20.1).
pub(crate) const FRAME_ENCODING_ERROR: u64 = 0x07;
pub(crate) const PROTOCOL_VIOLATION: u64 = 0x0a;

/// One parsed frame. Data borrows the decrypted packet.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame<'a> {
    Padding,
    Ping,
    Ack {
        largest: u64,
        delay: u64,
        /// Inclusive (low, high) ranges, highest first.
        ranges: Vec<(u64, u64)>,
    },
    ResetStream {
        id: u64,
        code: u64,
        final_size: u64,
    },
    StopSending {
        id: u64,
        code: u64,
    },
    Crypto {
        offset: u64,
        data: &'a [u8],
    },
    NewToken,
    Stream {
        id: u64,
        offset: u64,
        data: &'a [u8],
        fin: bool,
    },
    MaxData(u64),
    MaxStreamData {
        id: u64,
        max: u64,
    },
    MaxStreams {
        bidi: bool,
        max: u64,
    },
    /// `DATA_BLOCKED` / `STREAM_DATA_BLOCKED` / `STREAMS_BLOCKED`: informational.
    Blocked,
    NewConnectionId {
        seq: u64,
        retire_prior_to: u64,
        cid: &'a [u8],
        token: [u8; 16],
    },
    RetireConnectionId(u64),
    PathChallenge([u8; 8]),
    PathResponse,
    ConnectionClose {
        code: u64,
        app: bool,
        reason: &'a [u8],
    },
    HandshakeDone,
}

impl Frame<'_> {
    /// Ack-eliciting (RFC 9002 §2): everything but PADDING, ACK and `CONNECTION_CLOSE`.
    pub(crate) fn eliciting(&self) -> bool {
        !matches!(
            self,
            Self::Padding | Self::Ack { .. } | Self::ConnectionClose { .. }
        )
    }
}

/// Stream counts are at most 2^60 (RFC 9000 §19.11).
const MAX_STREAM_COUNT: u64 = 1 << 60;

/// Stream and CRYPTO data end at or below 2^62 - 1 (RFC 9000 §19.6, §19.8).
fn within_stream_limit(offset: u64, data: &[u8]) -> Result<(), u64> {
    if offset + data.len() as u64 >= 1 << 62 {
        return Err(FRAME_ENCODING_ERROR);
    }
    Ok(())
}

/// Parse the next frame; `Err(code)` is a transport error to close with.
#[expect(clippy::many_single_char_names, reason = "wire fields, read in order")]
#[expect(clippy::too_many_lines, reason = "one arm per frame type")]
pub(crate) fn parse<'a>(r: &mut Reader<'a>) -> Result<Frame<'a>, u64> {
    let e = FRAME_ENCODING_ERROR;
    let ty = r.varint().ok_or(e)?;
    let v = |r: &mut Reader<'a>| r.varint().ok_or(e);
    Ok(match ty {
        0x00 => {
            // Runs of PADDING are one frame.
            while r.buf.get(r.at) == Some(&0) {
                r.at += 1;
            }
            Frame::Padding
        }
        0x01 => Frame::Ping,
        0x02 | 0x03 => {
            let largest = v(r)?;
            let delay = v(r)?;
            let count = v(r)?;
            let first = v(r)?;
            let mut hi = largest;
            let mut lo = hi.checked_sub(first).ok_or(e)?;
            let mut ranges = Vec::with_capacity(count.min(16) as usize + 1);
            ranges.push((lo, hi));
            for _ in 0..count {
                let gap = v(r)?;
                let len = v(r)?;
                hi = lo.checked_sub(gap + 2).ok_or(e)?;
                lo = hi.checked_sub(len).ok_or(e)?;
                ranges.push((lo, hi));
            }
            if ty == 0x03 {
                for _ in 0..3 {
                    v(r)?;
                }
            }
            Frame::Ack {
                largest,
                delay,
                ranges,
            }
        }
        0x04 => Frame::ResetStream {
            id: v(r)?,
            code: v(r)?,
            final_size: v(r)?,
        },
        0x05 => Frame::StopSending {
            id: v(r)?,
            code: v(r)?,
        },
        0x06 => {
            let offset = v(r)?;
            let n = usize::try_from(v(r)?).map_err(|_| e)?;
            let data = r.bytes(n).ok_or(e)?;
            within_stream_limit(offset, data)?;
            Frame::Crypto { offset, data }
        }
        0x07 => {
            let n = usize::try_from(v(r)?).map_err(|_| e)?;
            r.bytes(n).ok_or(e)?;
            Frame::NewToken
        }
        0x08..=0x0f => {
            let id = v(r)?;
            let offset = if ty & 0x04 != 0 { v(r)? } else { 0 };
            let data = if ty & 0x02 != 0 {
                let n = usize::try_from(v(r)?).map_err(|_| e)?;
                r.bytes(n).ok_or(e)?
            } else {
                r.bytes(r.left()).ok_or(e)?
            };
            within_stream_limit(offset, data)?;
            Frame::Stream {
                id,
                offset,
                data,
                fin: ty & 0x01 != 0,
            }
        }
        0x10 => Frame::MaxData(v(r)?),
        0x11 => Frame::MaxStreamData {
            id: v(r)?,
            max: v(r)?,
        },
        0x12 | 0x13 => {
            let max = v(r)?;
            if max > MAX_STREAM_COUNT {
                return Err(e);
            }
            Frame::MaxStreams {
                bidi: ty == 0x12,
                max,
            }
        }
        0x14 => {
            v(r)?;
            Frame::Blocked
        }
        0x16 | 0x17 => {
            if v(r)? > MAX_STREAM_COUNT {
                return Err(e);
            }
            Frame::Blocked
        }
        0x15 => {
            v(r)?;
            v(r)?;
            Frame::Blocked
        }
        0x18 => {
            let seq = v(r)?;
            let retire_prior_to = v(r)?;
            let n = usize::from(r.u8().ok_or(e)?);
            if n == 0 || n > 20 || retire_prior_to > seq {
                return Err(e);
            }
            let cid = r.bytes(n).ok_or(e)?;
            let mut token = [0u8; 16];
            token.copy_from_slice(r.bytes(16).ok_or(e)?);
            Frame::NewConnectionId {
                seq,
                retire_prior_to,
                cid,
                token,
            }
        }
        0x19 => Frame::RetireConnectionId(v(r)?),
        0x1a => {
            let b = r.bytes(8).ok_or(e)?;
            let mut d = [0u8; 8];
            d.copy_from_slice(b);
            Frame::PathChallenge(d)
        }
        0x1b => {
            r.bytes(8).ok_or(e)?;
            Frame::PathResponse
        }
        0x1c | 0x1d => {
            let code = v(r)?;
            if ty == 0x1c {
                v(r)?; // frame type
            }
            let n = usize::try_from(v(r)?).map_err(|_| e)?;
            Frame::ConnectionClose {
                code,
                app: ty == 0x1d,
                reason: r.bytes(n).ok_or(e)?,
            }
        }
        0x1e => Frame::HandshakeDone,
        _ => return Err(e),
    })
}

/// Append an ACK frame for `ranges` (inclusive, highest first) with
/// `delay` already scaled by the ack-delay exponent.
pub(crate) fn put_ack(out: &mut Vec<u8>, ranges: &[(u64, u64)], delay: u64) {
    let Some(&(lo, hi)) = ranges.first() else {
        return;
    };
    out.push(0x02);
    put_varint(out, hi);
    put_varint(out, delay);
    put_varint(out, (ranges.len() - 1) as u64);
    put_varint(out, hi - lo);
    let mut prev_lo = lo;
    for &(lo, hi) in &ranges[1..] {
        put_varint(out, prev_lo - hi - 2);
        put_varint(out, hi - lo);
        prev_lo = lo;
    }
}

/// Bytes [`put_ack`] writes.
pub(crate) fn ack_len(ranges: &[(u64, u64)], delay: u64) -> usize {
    let Some(&(lo, hi)) = ranges.first() else {
        return 0;
    };
    let mut n = 1 + varint_len(hi) + varint_len(delay) + varint_len(ranges.len() as u64 - 1);
    n += varint_len(hi - lo);
    let mut prev_lo = lo;
    for &(lo, hi) in &ranges[1..] {
        n += varint_len(prev_lo - hi - 2) + varint_len(hi - lo);
        prev_lo = lo;
    }
    n
}

/// CRYPTO frame header for `len` bytes at `offset`.
pub(crate) fn put_crypto_header(out: &mut Vec<u8>, offset: u64, len: usize) {
    out.push(0x06);
    put_varint(out, offset);
    put_varint(out, len as u64);
}

/// Bytes of a CRYPTO header (excluding data).
pub(crate) fn crypto_header_len(offset: u64, len: usize) -> usize {
    1 + varint_len(offset) + varint_len(len as u64)
}

/// STREAM frame header (with explicit length; offset when non-zero).
#[expect(clippy::fn_params_excessive_bools, reason = "the FIN bit")]
pub(crate) fn put_stream_header(out: &mut Vec<u8>, id: u64, offset: u64, len: usize, fin: bool) {
    let mut ty = 0x0a;
    if offset != 0 {
        ty |= 0x04;
    }
    if fin {
        ty |= 0x01;
    }
    out.push(ty);
    put_varint(out, id);
    if offset != 0 {
        put_varint(out, offset);
    }
    put_varint(out, len as u64);
}

/// Bytes of a STREAM header for `len` data bytes.
pub(crate) fn stream_header_len(id: u64, offset: u64, len: usize) -> usize {
    1 + varint_len(id) + if offset == 0 { 0 } else { varint_len(offset) } + varint_len(len as u64)
}

/// Append `ty` followed by varints.
pub(crate) fn put_simple(out: &mut Vec<u8>, ty: u64, args: &[u64]) {
    put_varint(out, ty);
    for &a in args {
        put_varint(out, a);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_roundtrip() {
        let ranges = vec![(10, 12), (5, 7), (0, 2)];
        let mut b = Vec::new();
        put_ack(&mut b, &ranges, 3);
        assert_eq!(b.len(), ack_len(&ranges, 3), "length");
        let f = parse(&mut Reader::new(&b)).expect("parses");
        assert_eq!(
            f,
            Frame::Ack {
                largest: 12,
                delay: 3,
                ranges
            },
            "ack"
        );
    }

    #[test]
    fn stream_and_crypto_roundtrip() {
        let mut b = Vec::new();
        put_stream_header(&mut b, 4, 100, 3, true);
        b.extend_from_slice(b"abc");
        assert_eq!(b.len() - 3, stream_header_len(4, 100, 3), "header len");
        put_crypto_header(&mut b, 7, 2);
        b.extend_from_slice(b"xy");
        let mut r = Reader::new(&b);
        assert_eq!(
            parse(&mut r).expect("stream"),
            Frame::Stream {
                id: 4,
                offset: 100,
                data: b"abc",
                fin: true
            },
            "stream"
        );
        assert_eq!(
            parse(&mut r).expect("crypto"),
            Frame::Crypto {
                offset: 7,
                data: b"xy"
            },
            "crypto"
        );
        assert_eq!(r.left(), 0, "consumed");
    }

    /// Random bytes: the parser always progresses or errors, never reads
    /// past the payload; ACK ranges it returns are well-formed.
    #[test]
    fn hostile_frames_parse_or_error() {
        let mut rng = super::super::fuzz::Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..100_000 {
            let n = rng.below(64) as usize;
            let mut b = rng.bytes(n);
            if let Some(f) = b.first_mut() {
                *f &= 0x1f; // mostly known frame types
            }
            let mut r = Reader::new(&b);
            while r.left() > 0 {
                let at = r.at;
                match parse(&mut r) {
                    Ok(Frame::Ack {
                        largest, ranges, ..
                    }) => {
                        assert_eq!(ranges[0].1, largest, "first range ends at largest");
                        assert!(
                            ranges.windows(2).all(|w| w[1].1 + 1 < w[0].0),
                            "descending, gapped"
                        );
                        assert!(ranges.iter().all(|&(lo, hi)| lo <= hi), "ordered");
                    }
                    Ok(Frame::Stream { offset, data, .. } | Frame::Crypto { offset, data }) => {
                        assert!(offset + (data.len() as u64) < 1 << 62, "data limit");
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
                assert!(r.at > at && r.at <= b.len(), "progress inside the payload");
            }
        }
    }

    #[test]
    fn ack_ranges_roundtrip_randomly() {
        let mut rng = super::super::fuzz::Rng(0xdead_beef_cafe_f00d);
        for _ in 0..10_000 {
            let mut ranges = Vec::new();
            let mut hi = rng.below(1 << 40) + 1000;
            for _ in 0..=rng.below(10) {
                let lo = hi.saturating_sub(rng.below(50));
                ranges.push((lo, hi));
                let Some(next) = lo.checked_sub(2 + rng.below(50)) else {
                    break;
                };
                hi = next;
            }
            let delay = rng.below(1 << 30);
            let mut b = Vec::new();
            put_ack(&mut b, &ranges, delay);
            assert_eq!(b.len(), ack_len(&ranges, delay), "length");
            let f = parse(&mut Reader::new(&b)).expect("parses");
            assert_eq!(
                f,
                Frame::Ack {
                    largest: ranges[0].1,
                    delay,
                    ranges
                },
                "roundtrip"
            );
        }
    }

    #[test]
    fn malformed_frames_are_errors() {
        // ACK whose first range goes below zero.
        assert_eq!(
            parse(&mut Reader::new(&[0x02, 0x01, 0x00, 0x00, 0x05])),
            Err(FRAME_ENCODING_ERROR),
            "underflow"
        );
        assert_eq!(
            parse(&mut Reader::new(&[0x06, 0x00, 0x05, 1])),
            Err(FRAME_ENCODING_ERROR),
            "short"
        );
        assert_eq!(
            parse(&mut Reader::new(&[0x40, 0x30])),
            Err(FRAME_ENCODING_ERROR),
            "unknown"
        );
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Any 12 bytes: a frame parses inside them (with progress) or errors.
    #[kani::proof]
    #[kani::unwind(13)]
    fn parse_progresses_in_bounds() {
        let b: [u8; 12] = kani::any();
        let mut r = Reader::new(&b);
        if parse(&mut r).is_ok() {
            assert!(r.at > 0 && r.at <= b.len());
        }
    }
}
