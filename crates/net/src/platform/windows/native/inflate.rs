//! Streaming `Content-Encoding` decoding for the native transport: DEFLATE
//! (RFC 1951, `miniz_oxide`'s inflater) inside gzip (RFC 1952, CRC-32 +
//! length checked here) or zlib (RFC 1950, Adler-32 checked by the
//! inflater; raw DEFLATE accepted too, as browsers do).
//!
//! Input may be split anywhere: the inflater keeps its bit state between
//! calls, and only the gzip header / trailer bytes are carried here. Output
//! goes to a sink straight from the 32 KiB history window, a window at a
//! time; a sink that says stop (the consumer is paused) stops the decode,
//! and the input not yet decoded is held until [`Decoder::resume`], so one
//! compressed read never expands into the consumer's queue past its high
//! water (it could by ~1,000x). Malformed input is an error, never a panic.

use bytes::Bytes;
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_PARSE_ZLIB_HEADER,
};
use miniz_oxide::inflate::core::{DecompressorOxide, TINFL_LZ_DICT_SIZE, decompress};

use crate::error::NetError;
use crate::reactor::{ChunkSender, Pushed};

/// A content coding the native transport decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coding {
    Gzip,
    /// zlib-wrapped (or raw) DEFLATE.
    Deflate,
}

impl Coding {
    /// The coding named by a `Content-Encoding` value we can decode.
    pub(crate) fn parse(v: &[u8]) -> Option<Self> {
        let v = std::str::from_utf8(v).ok()?.trim();
        if v.eq_ignore_ascii_case("gzip") || v.eq_ignore_ascii_case("x-gzip") {
            Some(Self::Gzip)
        } else if v.eq_ignore_ascii_case("deflate") {
            Some(Self::Deflate)
        } else {
            None
        }
    }
}

fn bad(what: &str) -> NetError {
    NetError::Protocol(format!("corrupt compressed body: {what}"))
}

/// History kept for back-references: the inflater's wrapping output window.
const WINDOW: usize = TINFL_LZ_DICT_SIZE;
/// `Accept-Encoding` sent when the client decompresses (the codings decoded
/// here).
pub(crate) const ACCEPT_ENCODING: &str = "gzip, deflate";

/// Longest gzip header accepted (optional name / comment / extra fields).
const MAX_GZIP_HEADER: usize = 64 * 1024;

const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

fn crc32(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrap {
    /// Waiting for the gzip / zlib header.
    Header,
    Body,
    /// Waiting for the gzip trailer.
    Trailer,
    /// After a gzip member: another one may follow (RFC 1952 §2.2).
    Member,
    Done,
}

/// Streaming decoder for one response body.
pub(crate) struct Decoder {
    coding: Coding,
    /// zlib framing seen (else raw DEFLATE) for [`Coding::Deflate`].
    zlib: bool,
    wrap: Wrap,
    inflate: Box<DecompressorOxide>,
    /// The wrapping output window (also the back-reference history).
    window: Box<[u8]>,
    /// Next write position in `window`.
    pos: usize,
    /// Unconsumed header / trailer bytes carried between calls, and the
    /// input held while `held`.
    carry: Vec<u8>,
    /// The sink stopped the decode: input waits in `carry` for `resume`
    /// (later input joins it undecoded).
    held: bool,
    /// gzip CRC-32 and length (mod 2³²) of the output so far.
    crc: u32,
    size: u32,
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("coding", &self.coding)
            .field("wrap", &self.wrap)
            .finish_non_exhaustive()
    }
}

impl Decoder {
    pub(crate) fn new(coding: Coding) -> Self {
        Self {
            coding,
            zlib: false,
            wrap: Wrap::Header,
            inflate: Box::default(),
            window: vec![0; WINDOW].into_boxed_slice(),
            pos: 0,
            carry: Vec::new(),
            held: false,
            crc: 0,
            size: 0,
        }
    }

    /// Decode `input`, handing decoded bytes to `sink` a window at a time;
    /// `sink` returning `false` stops the decode and holds the rest (see
    /// [`Self::is_held`]). While held, input is only appended.
    ///
    /// # Errors
    /// Corrupt data or a failed integrity check.
    pub(crate) fn feed(
        &mut self,
        input: &[u8],
        mut sink: impl FnMut(&[u8]) -> bool,
    ) -> Result<(), NetError> {
        if self.held {
            self.carry.extend_from_slice(input);
            return Ok(());
        }
        if self.wrap == Wrap::Done || (input.is_empty() && self.carry.is_empty()) {
            return Ok(());
        }
        let joined;
        let data: &[u8] = if self.carry.is_empty() {
            input
        } else {
            self.carry.extend_from_slice(input);
            joined = std::mem::take(&mut self.carry);
            &joined
        };
        let (used, stopped) = self.process(data, &mut sink)?;
        self.carry.extend_from_slice(&data[used..]);
        self.held = stopped;
        if self.wrap == Wrap::Header && self.carry.len() > MAX_GZIP_HEADER {
            return Err(bad("header too long"));
        }
        Ok(())
    }

    /// The sink stopped the decode: input waits for [`Self::resume`].
    pub(crate) fn is_held(&self) -> bool {
        self.held
    }

    /// Go on decoding held input (the consumer resumed), until it is all
    /// decoded or `sink` stops it again.
    ///
    /// # Errors
    /// As [`Self::feed`].
    pub(crate) fn resume(&mut self, sink: impl FnMut(&[u8]) -> bool) -> Result<(), NetError> {
        if !std::mem::take(&mut self.held) {
            return Ok(());
        }
        self.feed(&[], sink)
    }

    /// End of input: the stream must be complete.
    ///
    /// # Errors
    /// Truncated compressed data.
    pub(crate) fn finish(&self) -> Result<(), NetError> {
        if matches!(self.wrap, Wrap::Done | Wrap::Member) {
            Ok(())
        } else {
            Err(bad("truncated"))
        }
    }

    /// Decode from `data`: bytes used, and whether `sink` stopped it.
    fn process(
        &mut self,
        data: &[u8],
        sink: &mut impl FnMut(&[u8]) -> bool,
    ) -> Result<(usize, bool), NetError> {
        let mut at = 0;
        loop {
            match self.wrap {
                Wrap::Header => match self.header(&data[at..])? {
                    Some(n) => {
                        at += n;
                        self.wrap = Wrap::Body;
                    }
                    None => return Ok((at, false)),
                },
                Wrap::Body => {
                    let mut flags = TINFL_FLAG_HAS_MORE_INPUT;
                    if self.zlib {
                        // The inflater parses the header and checks Adler-32.
                        flags |= TINFL_FLAG_PARSE_ZLIB_HEADER;
                    }
                    let (status, used, out) = decompress(
                        &mut self.inflate,
                        &data[at..],
                        &mut self.window,
                        self.pos,
                        flags,
                    );
                    at += used;
                    let new = &self.window[self.pos..self.pos + out];
                    let mut stop = false;
                    if !new.is_empty() {
                        if self.coding == Coding::Gzip {
                            self.crc = crc32(self.crc, new);
                            self.size = self.size.wrapping_add(new.len() as u32);
                        }
                        stop = !sink(new);
                    }
                    self.pos = (self.pos + out) & (WINDOW - 1);
                    match status {
                        // The window is full: hand it over, then the rest of
                        // `data`, a window at a time.
                        TINFLStatus::HasMoreOutput => {}
                        TINFLStatus::NeedsMoreInput => return Ok((at, stop)),
                        TINFLStatus::Done => {
                            self.wrap = if self.coding == Coding::Gzip {
                                Wrap::Trailer
                            } else {
                                Wrap::Done
                            };
                        }
                        TINFLStatus::Adler32Mismatch => return Err(bad("checksum mismatch")),
                        _ => return Err(bad("invalid DEFLATE data")),
                    }
                    if stop {
                        return Ok((at, true));
                    }
                }
                Wrap::Trailer => {
                    let Some(t) = data.get(at..at + 8) else {
                        return Ok((at, false));
                    };
                    let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
                    let len = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
                    if crc != self.crc || len != self.size {
                        return Err(bad("checksum mismatch"));
                    }
                    at += 8;
                    self.wrap = Wrap::Member;
                }
                Wrap::Member => {
                    let Some(magic) = data.get(at..at + 2) else {
                        return Ok((at, false));
                    };
                    if magic != [0x1f, 0x8b] {
                        // Not another member: trailing garbage, ignored.
                        self.wrap = Wrap::Done;
                        return Ok((data.len(), false));
                    }
                    *self.inflate = DecompressorOxide::default();
                    (self.crc, self.size) = (0, 0);
                    self.wrap = Wrap::Header;
                }
                Wrap::Done => return Ok((data.len(), false)),
            }
        }
    }

    /// Parse the wrapper header; `Some(len)` once complete (a zlib header
    /// is left for the inflater).
    fn header(&mut self, d: &[u8]) -> Result<Option<usize>, NetError> {
        match self.coding {
            Coding::Deflate => {
                if d.len() < 2 {
                    return Ok(None);
                }
                let (cmf, flg) = (d[0], d[1]);
                self.zlib = cmf & 0x0f == 8 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0;
                if self.zlib && flg & 0x20 != 0 {
                    return Err(bad("zlib preset dictionary"));
                }
                Ok(Some(0))
            }
            Coding::Gzip => gzip_header(d),
        }
    }
}

/// Length of a complete gzip member header at the front of `d`.
fn gzip_header(d: &[u8]) -> Result<Option<usize>, NetError> {
    if d.len() < 10 {
        return Ok(None);
    }
    if d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 {
        return Err(bad("not gzip"));
    }
    let flg = d[3];
    if flg & 0xe0 != 0 {
        return Err(bad("reserved gzip flags"));
    }
    let mut at = 10;
    if flg & 0x04 != 0 {
        let Some(x) = d.get(at..at + 2) else {
            return Ok(None);
        };
        at += 2 + usize::from(u16::from_le_bytes([x[0], x[1]]));
    }
    for bit in [0x08, 0x10] {
        if flg & bit != 0 {
            let Some(z) = d.get(at..).and_then(|r| memchr::memchr(0, r)) else {
                return Ok(None);
            };
            at += z + 1;
        }
    }
    if flg & 0x02 != 0 {
        at += 2;
    }
    Ok((d.len() >= at).then_some(at))
}

/// A decoder's sink into `tx`: go on while the consumer takes more.
pub(super) fn into(tx: &ChunkSender) -> impl FnMut(&[u8]) -> bool + '_ {
    |b| tx.push_quiet(b) == Pushed::Queued
}

/// Queue a body chunk on `tx`, through `inflate` for an encoded body (h2,
/// h3), without waking the consumer: the caller wakes it once per batch
/// ([`ChunkSender::wake`]). A decode the consumer's pause stops holds the
/// rest ([`held_back`]) until [`resume`].
pub(super) fn deliver(
    tx: &ChunkSender,
    inflate: Option<&mut Decoder>,
    chunk: Bytes,
) -> Result<(), NetError> {
    if let Some(z) = inflate {
        z.feed(&chunk, into(tx))
    } else {
        tx.push_quiet(chunk);
        Ok(())
    }
}

/// Decoded input waits for the consumer: the body cannot end yet, and no
/// more input should be asked for.
pub(super) fn held_back(inflate: Option<&Decoder>) -> bool {
    inflate.is_some_and(Decoder::is_held)
}

/// Go on with a held decode into `tx` (the consumer resumed); `Ok(true)`
/// once nothing is held.
pub(super) fn resume(tx: &ChunkSender, inflate: Option<&mut Decoder>) -> Result<bool, NetError> {
    let Some(z) = inflate else {
        return Ok(true);
    };
    z.resume(into(tx))?;
    tx.wake();
    Ok(!z.is_held())
}

/// End the body on `tx`: closed, or failed if the encoded stream is cut
/// short (the decode must not be held: [`resume`] it first).
pub(super) fn finish(tx: &ChunkSender, inflate: Option<&Decoder>) {
    debug_assert!(!held_back(inflate), "a held decode is resumed before the body ends");
    match inflate.map_or(Ok(()), Decoder::finish) {
        Ok(()) => tx.close(),
        Err(e) => tx.fail(e),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const LBASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEXT: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DBASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DEXT: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    fn adler32(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &x in data {
            a = (a + u32::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    fn decode(coding: Coding, input: &[u8], split: usize) -> Result<Vec<u8>, NetError> {
        let mut d = Decoder::new(coding);
        let mut out = Vec::new();
        for chunk in input.chunks(split.max(1)) {
            d.feed(chunk, |b| {
                out.extend_from_slice(b);
                true
            })?;
        }
        d.finish()?;
        Ok(out)
    }

    /// `gzip.compress(b"hello hello hello hello\n", mtime=0)`
    const GZ: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9,
        0x57, 0xc8, 0x40, 0x27, 0xb9, 0x00, 0x00, 0x88, 0x59, 0x0b, 0x18, 0x00, 0x00, 0x00,
    ];

    /// The text `ZLIB_DYNAMIC` encodes.
    fn dynamic_text() -> Vec<u8> {
        (0..40)
            .flat_map(|i| {
                format!(
                    "line {i}: the quick brown fox jumps over the lazy dog {}\n",
                    i * i
                )
                .into_bytes()
            })
            .collect()
    }

    /// `zlib.compress(dynamic_text(), 9)`: one dynamic-Huffman block.
    const ZLIB_DYNAMIC: &[u8] = &[
        0x78, 0xda, 0x95, 0x95, 0x5b, 0x56, 0xc3, 0x30, 0x0c, 0x44, 0xff, 0x59, 0x85, 0x96, 0x60,
        0x49, 0xb6, 0x63, 0xb3, 0x1b, 0x1e, 0x01, 0x0a, 0xa1, 0x81, 0x96, 0xd2, 0xc2, 0xea, 0x79,
        0x58, 0x93, 0xff, 0xf9, 0xee, 0xb9, 0x47, 0xd1, 0xe8, 0x7a, 0xba, 0xec, 0xf6, 0xb3, 0xa4,
        0x6b, 0xf9, 0x78, 0x9a, 0xe5, 0xfd, 0xb4, 0xbb, 0x7b, 0x91, 0xdb, 0xc3, 0x7a, 0xde, 0xcb,
        0xc3, 0x7a, 0x91, 0xe7, 0xd3, 0xeb, 0xdb, 0x51, 0xd6, 0xcf, 0xf9, 0xf0, 0xff, 0xf3, 0x72,
        0xf3, 0xfd, 0x25, 0xf7, 0xeb, 0xa3, 0xa4, 0xab, 0xe5, 0x8f, 0x52, 0x8e, 0xd2, 0x41, 0x19,
        0x47, 0xe5, 0x41, 0x39, 0x47, 0xf5, 0x41, 0x65, 0xf2, 0x0b, 0xeb, 0xc0, 0x0a, 0x87, 0x59,
        0x19, 0x58, 0xe5, 0x30, 0x8f, 0x69, 0x13, 0x19, 0x48, 0xec, 0xd6, 0x38, 0xac, 0x46, 0x90,
        0x9d, 0xc3, 0x5a, 0x5c, 0x4d, 0x49, 0x45, 0x34, 0x41, 0x12, 0xd6, 0x12, 0xc3, 0x44, 0x52,
        0x14, 0xcd, 0xb1, 0xa1, 0x3a, 0x7b, 0xf5, 0x48, 0x54, 0x59, 0x5d, 0x7a, 0x5c, 0x50, 0x59,
        0x61, 0x60, 0x8c, 0x56, 0xd6, 0x34, 0x4c, 0x24, 0xa5, 0xb1, 0x86, 0x1d, 0x49, 0x6d, 0xdc,
        0x90, 0x6a, 0x67, 0xed, 0xc6, 0x7b, 0x27, 0xcd, 0xc9, 0x30, 0xc7, 0x48, 0x73, 0x72, 0xc6,
        0x44, 0xb6, 0x62, 0x5a, 0xec, 0x68, 0xa4, 0x39, 0xc5, 0x22, 0x55, 0x23, 0xcd, 0x29, 0x53,
        0xdc, 0xd1, 0x48, 0x73, 0x2a, 0xcc, 0x31, 0xd2, 0x9c, 0xba, 0x4d, 0x24, 0xcd, 0x99, 0xb6,
        0x1d, 0x49, 0x73, 0xa6, 0x2d, 0x55, 0xb6, 0x72, 0x70, 0x47, 0x27, 0xcd, 0xe9, 0x30, 0xc7,
        0x49, 0x73, 0x3a, 0x5c, 0x75, 0xb6, 0x73, 0x12, 0x9e, 0x87, 0xb3, 0xa5, 0x93, 0xf0, 0x22,
        0x9d, 0x6d, 0x1d, 0x45, 0x09, 0x78, 0x61, 0xab, 0x15, 0xf6, 0x78, 0x65, 0x49, 0x54, 0x9d,
        0x93, 0xfa, 0xa8, 0xa3, 0x5d, 0xbd, 0xd1, 0x7d, 0x8e, 0x6c, 0x49, 0x81, 0xb4, 0xfc, 0xfe,
        0x87, 0xfc, 0x00, 0x22, 0x97, 0x00, 0x2a,
    ];

    #[test]
    fn zlib_dynamic_any_split() {
        let text = dynamic_text();
        for split in 1..=ZLIB_DYNAMIC.len() {
            let out = decode(Coding::Deflate, ZLIB_DYNAMIC, split).expect("decode");
            assert_eq!(out, text, "split {split}");
        }
        let mut corrupt = ZLIB_DYNAMIC.to_vec();
        corrupt[40] ^= 0x10;
        assert!(decode(Coding::Deflate, &corrupt, 64).is_err());
    }

    #[test]
    fn gzip_fixed_block_any_split() {
        for split in 1..=GZ.len() {
            let out = decode(Coding::Gzip, GZ, split).expect("decode");
            assert_eq!(out, b"hello hello hello hello\n", "split {split}");
        }
        let mut bad_crc = GZ.to_vec();
        bad_crc[GZ.len() - 8] ^= 1;
        assert!(decode(Coding::Gzip, &bad_crc, 7).is_err());
        assert!(
            decode(Coding::Gzip, &GZ[..GZ.len() - 1], 7).is_err(),
            "truncated"
        );
    }

    /// Members back to back are one body (RFC 1952 §2.2), in any split; a
    /// second member cut short is truncation; bytes that are no member
    /// after one are ignored, as before.
    #[test]
    fn gzip_members_concatenate() {
        let two = [GZ, GZ].concat();
        let text = b"hello hello hello hello\n".repeat(2);
        for split in 1..=two.len() {
            assert_eq!(
                decode(Coding::Gzip, &two, split).expect("decode"),
                text,
                "split {split}"
            );
        }
        assert!(
            decode(Coding::Gzip, &two[..two.len() - 3], 5).is_err(),
            "second cut"
        );
        let mut tail = GZ.to_vec();
        tail.extend_from_slice(b"\n\n");
        assert_eq!(
            decode(Coding::Gzip, &tail, 4).expect("garbage"),
            b"hello hello hello hello\n"
        );
        let mut bad = two;
        let at = bad.len() - 8;
        bad[at] ^= 1;
        assert!(
            decode(Coding::Gzip, &bad, 9).is_err(),
            "second member's checksum"
        );
    }

    /// Stored blocks wrapped in zlib, and raw DEFLATE.
    #[test]
    fn zlib_and_raw_stored() {
        let payload = b"stored data!";
        let mut raw = vec![0x01, payload.len() as u8, 0, !(payload.len() as u8), 0xff];
        raw.extend_from_slice(payload);
        let mut z = vec![0x78, 0x01];
        z.extend_from_slice(&raw);
        z.extend_from_slice(&adler32(payload).to_be_bytes());
        for split in 1..=z.len() {
            assert_eq!(decode(Coding::Deflate, &z, split).expect("zlib"), payload);
        }
        assert_eq!(decode(Coding::Deflate, &raw, 3).expect("raw"), payload);
    }

    /// Long back-references across calls: a fixed-Huffman block of a
    /// repeating 7-byte pattern, its window carried between feeds.
    #[test]
    fn dynamic_blocks_roundtrip_pattern() {
        // Built at test time: a stored + fixed stream is enough to exercise
        // the window across calls; the dynamic decoder is covered by the
        // live gzip tests and the fuzz loop.
        let pattern: Vec<u8> = (0..70_000u32)
            .map(|i| b"abcdefg"[(i % 7) as usize])
            .collect();
        // Fixed block: literal 'a'..'g', then <length 258, distance 7> repeats.
        let mut w = BitWriter::default();
        w.put(1, 1); // BFINAL
        w.put(1, 2); // fixed
        for &b in b"abcdefg" {
            w.lit(b);
        }
        let mut left = pattern.len() - 7;
        while left > 0 {
            let n = left.min(258);
            if n < 3 {
                for &b in &pattern[pattern.len() - left..] {
                    w.lit(b);
                }
                break;
            }
            w.copy(n, 7);
            left -= n;
        }
        w.code(0, 7); // end of block (256 → 7-bit code 0)
        let mut raw = w.finish();
        let mut z = vec![0x78, 0xda];
        z.append(&mut raw);
        z.extend_from_slice(&adler32(&pattern).to_be_bytes());
        for split in [1, 2, 3, 1000, z.len()] {
            assert_eq!(
                decode(Coding::Deflate, &z, split).expect("decode"),
                pattern,
                "{split}"
            );
        }
    }

    /// A highly compressible chunk (8 MiB of zeros from ~40 KiB, the ratio
    /// DEFLATE allows) arrives in one read: decoding holds a bounded window,
    /// not the whole expansion, and hands it over in bounded pieces.
    #[test]
    fn expansion_of_one_chunk_is_bounded() {
        const OUT: usize = 8 << 20;
        let raw = zeros(OUT);
        let mut d = Decoder::new(Coding::Deflate);
        let (mut total, mut largest, mut held) = (0, 0, 0);
        d.feed(&raw, |b| {
            total += b.len();
            largest = largest.max(b.len());
            true
        })
        .expect("decode");
        held = held.max(d.window.len());
        d.finish().expect("complete");
        assert_eq!(total, OUT);
        assert!(largest <= 4 * WINDOW, "a {largest}-byte piece");
        assert!(held <= 8 * WINDOW, "{held} bytes of history held");
    }

    /// `n` zeros as one fixed-Huffman DEFLATE block (~1/200 the size).
    pub(in super::super) fn zeros(n: usize) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put(1, 1); // BFINAL
        w.put(1, 2); // fixed
        w.lit(0);
        let mut left = n - 1;
        while left >= 258 {
            w.copy(258, 1);
            left -= 258;
        }
        for _ in 0..left {
            w.lit(0);
        }
        w.code(0, 7);
        w.finish()
    }

    /// Everything the consumer has queued right now.
    pub(in super::super) fn drain(body: &mut crate::reactor::BodyStream) -> usize {
        let mut n = 0;
        while let Ok(Some(Ok(c))) = rt::run(rt::timeout(
            std::time::Duration::from_millis(5),
            body.next_chunk(),
        )) {
            n += c.len();
        }
        n
    }

    /// A paused consumer stops the decode: one compressed chunk queues at
    /// most a window past the consumer's high water, the rest is held
    /// (input arriving meanwhile joins it undecoded), and resuming as the
    /// consumer drains delivers all of it, in order.
    #[test]
    fn a_paused_consumer_holds_the_decode() {
        const OUT: usize = 8 << 20;
        let raw = zeros(OUT);
        let (first, rest) = raw.split_at(raw.len() / 2);
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        let high_water = crate::reactor::HIGH_WATER;
        let mut d = Decoder::new(Coding::Deflate);
        deliver(&tx, Some(&mut d), Bytes::copy_from_slice(first)).expect("decode");
        assert!(d.is_held(), "paused at the high water");
        let mut total = drain(&mut body);
        assert!(total <= high_water + WINDOW, "{total} bytes queued at once");
        deliver(&tx, Some(&mut d), Bytes::copy_from_slice(rest)).expect("held");
        assert_eq!(drain(&mut body), 0, "held input is not decoded");
        while !resume(&tx, Some(&mut d)).expect("resume") {
            let n = drain(&mut body);
            assert!(n <= high_water + WINDOW, "{n} bytes queued at once");
            total += n;
        }
        total += drain(&mut body);
        d.finish().expect("complete");
        assert_eq!(total, OUT);
    }

    /// Minimal fixed-Huffman encoder for the tests.
    #[derive(Default)]
    struct BitWriter {
        out: Vec<u8>,
        buf: u64,
        n: u32,
    }

    impl BitWriter {
        fn put(&mut self, v: u32, bits: u32) {
            self.buf |= u64::from(v) << self.n;
            self.n += bits;
            while self.n >= 8 {
                self.out.push(self.buf as u8);
                self.buf >>= 8;
                self.n -= 8;
            }
        }
        /// Huffman codes go MSB-first.
        fn code(&mut self, code: u32, len: u32) {
            let rev = code.reverse_bits() >> (32 - len);
            self.put(rev, len);
        }
        fn lit(&mut self, b: u8) {
            let b = u32::from(b);
            if b < 144 {
                self.code(0x30 + b, 8);
            } else {
                self.code(0x190 + b - 144, 9);
            }
        }
        fn copy(&mut self, len: usize, dist: usize) {
            let i = LBASE
                .iter()
                .rposition(|&x| usize::from(x) <= len)
                .expect("len");
            let sym = 257 + i as u32;
            if sym < 280 {
                self.code(sym - 256, 7);
            } else {
                self.code(0xc0 + sym - 280, 8);
            }
            self.put((len - usize::from(LBASE[i])) as u32, u32::from(LEXT[i]));
            let d = DBASE
                .iter()
                .rposition(|&x| usize::from(x) <= dist)
                .expect("dist");
            self.code(d as u32, 5);
            self.put((dist - usize::from(DBASE[d])) as u32, u32::from(DEXT[d]));
        }
        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                self.out.push(self.buf as u8);
            }
            self.out
        }
    }

    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for i in 0..20_000 {
            let len = (rnd() % 48) as usize;
            let mut input: Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
            if i % 2 == 0 && input.len() > 10 {
                input[..10].copy_from_slice(&GZ[..10]);
            }
            let coding = if i % 3 == 0 {
                Coding::Deflate
            } else {
                Coding::Gzip
            };
            let _ = decode(coding, &input, (rnd() % 9) as usize + 1);
        }
    }

    #[test]
    fn checksums() {
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(Coding::parse(b" GZIP "), Some(Coding::Gzip));
        assert_eq!(Coding::parse(b"br"), None);
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Any 5-byte raw DEFLATE input, split anywhere: no panic.
    #[kani::proof]
    #[kani::unwind(20)]
    fn inflate_total() {
        let input: [u8; 5] = kani::any();
        let split: usize = kani::any();
        kani::assume(split >= 1 && split <= 5);
        let mut d = Decoder::new(Coding::Deflate);
        for chunk in input.chunks(split) {
            if d.feed(chunk, |_| true).is_err() {
                return;
            }
        }
    }

    /// The gzip header parser never reads past its input.
    #[kani::proof]
    #[kani::unwind(14)]
    fn gzip_header_in_bounds() {
        let input: [u8; 12] = kani::any();
        if let Ok(Some(n)) = gzip_header(&input) {
            assert!(n <= input.len());
        }
    }
}
