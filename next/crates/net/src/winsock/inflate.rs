//! `Content-Encoding` decoding, sans I/O: DEFLATE ([`miniz_oxide`]'s inflater) inside gzip
//! (RFC 1952, CRC-32 and length checked here, members concatenated) or zlib (RFC 1950, Adler-32
//! checked by the inflater; raw DEFLATE is accepted too, as browsers do).
//!
//! [`Inflater::step`] never produces more than the caller's `credit`: the exchange's window
//! bounds a response however well it compresses (a DEFLATE stream expands ~1000x). What it
//! decoded beyond the credit waits in the 32 KiB history window for the next step, so the
//! caller holds only the input it has not yet consumed. Truncation, trailing garbage and
//! corrupt data are errors, never panics.

use std::ops::Range;

use bytes::BytesMut;
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{
        DecompressorOxide, TINFL_LZ_DICT_SIZE, decompress,
        inflate_flags::{TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_PARSE_ZLIB_HEADER},
    },
};

use crate::{Error, Headers, Kind};

/// Longest gzip header accepted (name, comment and extra fields included).
const MAX_GZIP_HEADER: usize = 64 * 1024;
/// The inflater's wrapping output window, also its back-reference history.
const WINDOW: usize = TINFL_LZ_DICT_SIZE;

const fn bad(ctx: &'static str) -> Error {
    Error::new(Kind::Protocol, ctx)
}

/// A content coding this module decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coding {
    /// `gzip` (and `x-gzip`).
    Gzip,
    /// `deflate`: zlib-wrapped, or raw DEFLATE.
    Deflate,
}

/// The coding of a response with these `headers`, when it is one we decode; a stack of codings
/// (`gzip, br`) or any other is left alone. The caller drops `Content-Encoding` and
/// `Content-Length` from the headers it delivers when it decodes ([`Headers::remove`]), and
/// must not run a body-less response (HEAD, 204, 304, `Content-Length: 0`) through an inflater.
pub(crate) fn coding(headers: &Headers) -> Option<Coding> {
    let mut all = headers.get_all("content-encoding");
    let value = all.next()?.trim();
    if all.next().is_some() {
        None
    } else if value.eq_ignore_ascii_case("gzip") || value.eq_ignore_ascii_case("x-gzip") {
        Some(Coding::Gzip)
    } else if value.eq_ignore_ascii_case("deflate") {
        Some(Coding::Deflate)
    } else {
        None
    }
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// The CRC-32 of `data`, continuing from `crc` (0 to start).
fn crc32(crc: u32, data: &[u8]) -> u32 {
    !data.iter().fold(!crc, |c, &b| {
        CRC_TABLE[usize::from((c as u8) ^ b)] ^ (c >> 8)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wrap {
    /// Waiting for the gzip header, or the two bytes that tell zlib from raw DEFLATE.
    Header,
    /// Inside the DEFLATE stream.
    Body,
    /// Waiting for the gzip trailer.
    Trailer,
    /// After a gzip member: complete, though another may follow (RFC 1952 §2.2).
    Member,
    /// After the zlib or raw DEFLATE stream: complete.
    End,
}

/// A streaming decoder for one response body.
pub(crate) struct Inflater {
    coding: Coding,
    wrap: Wrap,
    /// zlib framing seen (else raw DEFLATE), for [`Coding::Deflate`].
    zlib: bool,
    inflate: Box<DecompressorOxide>,
    window: Box<[u8]>,
    /// The next write position in `window`.
    pos: usize,
    /// Decoded bytes in `window` not yet handed out.
    held: Range<usize>,
    /// gzip: the CRC-32 and length (mod 2^32) of the member's output so far.
    crc: u32,
    size: u32,
}

impl std::fmt::Debug for Inflater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (f.debug_struct("Inflater"))
            .field("coding", &self.coding)
            .field("wrap", &self.wrap)
            .finish_non_exhaustive()
    }
}

impl Inflater {
    /// A decoder for a body encoded as `coding`.
    pub(crate) fn new(coding: Coding) -> Self {
        Self {
            coding,
            wrap: Wrap::Header,
            zlib: false,
            inflate: Box::default(),
            window: vec![0; WINDOW].into_boxed_slice(),
            pos: 0,
            held: 0..0,
            crc: 0,
            size: 0,
        }
    }

    /// Decodes from the front of `input`, appending at most `credit` bytes to `out`. Returns
    /// the input consumed (the caller keeps the rest, and offers it again with its next input)
    /// and whether the stream is complete (a gzip member boundary counts).
    ///
    /// Call again when more input arrives, and when credit returns after a step that filled
    /// it (even with no new input: decoded bytes may be waiting). A step that fills less than
    /// its credit and consumes less than its input is waiting for more input.
    ///
    /// # Errors
    /// [`Kind::Protocol`] for corrupt data, a failed checksum, a bad or over-long header, or
    /// bytes after the end of the stream.
    pub(crate) fn step(
        &mut self,
        input: &[u8],
        mut credit: usize,
        out: &mut BytesMut,
    ) -> Result<(usize, bool), Error> {
        let mut at = 0;
        loop {
            let take = self.held.len().min(credit);
            out.extend_from_slice(&self.window[self.held.start..self.held.start + take]);
            self.held.start += take;
            credit -= take;
            if !self.held.is_empty() {
                return Ok((at, false));
            }
            let rest = &input[at..];
            match self.wrap {
                Wrap::Header => match self.header(rest)? {
                    Some(n) => (at, self.wrap) = (at + n, Wrap::Body),
                    None => return Ok((at, false)),
                },
                Wrap::Body => {
                    if credit == 0 {
                        return Ok((at, false));
                    }
                    let flags = TINFL_FLAG_HAS_MORE_INPUT
                        | if self.zlib {
                            TINFL_FLAG_PARSE_ZLIB_HEADER
                        } else {
                            0
                        };
                    let (status, used, n) =
                        decompress(&mut self.inflate, rest, &mut self.window, self.pos, flags);
                    at += used;
                    self.held = self.pos..self.pos + n;
                    self.pos = (self.pos + n) & (WINDOW - 1);
                    if self.coding == Coding::Gzip {
                        self.crc = crc32(self.crc, &self.window[self.held.clone()]);
                        self.size = self.size.wrapping_add(n as u32);
                    }
                    match status {
                        TINFLStatus::Done if self.coding == Coding::Gzip => {
                            self.wrap = Wrap::Trailer;
                        }
                        TINFLStatus::Done => self.wrap = Wrap::End,
                        TINFLStatus::HasMoreOutput | TINFLStatus::NeedsMoreInput => {
                            if used == 0 && n == 0 {
                                return Ok((at, false));
                            }
                        }
                        TINFLStatus::Adler32Mismatch => {
                            return Err(bad("compressed body checksum"));
                        }
                        _ => return Err(bad("corrupt compressed body")),
                    }
                }
                Wrap::Trailer => {
                    let Some(&[c0, c1, c2, c3, s0, s1, s2, s3]) = rest.first_chunk::<8>() else {
                        return Ok((at, false));
                    };
                    let (crc, size) = (
                        u32::from_le_bytes([c0, c1, c2, c3]),
                        u32::from_le_bytes([s0, s1, s2, s3]),
                    );
                    if (crc, size) != (self.crc, self.size) {
                        return Err(bad("compressed body checksum"));
                    }
                    (at, self.wrap) = (at + 8, Wrap::Member);
                }
                Wrap::Member => match rest {
                    [] => return Ok((at, true)),
                    [0x1f] => return Ok((at, false)),
                    [0x1f, 0x8b, ..] => {
                        *self.inflate = DecompressorOxide::default();
                        (self.crc, self.size, self.wrap) = (0, 0, Wrap::Header);
                    }
                    _ => return Err(bad("bytes after the compressed body")),
                },
                Wrap::End if rest.is_empty() => return Ok((at, true)),
                Wrap::End => return Err(bad("bytes after the compressed body")),
            }
        }
    }

    /// The input ended with `unconsumed` bytes the last step left: whether the stream was
    /// complete, all decoded bytes handed out and no input left over. A body that never had a
    /// byte (chunked, an immediate last chunk) is an empty one, not a truncated one.
    ///
    /// # Errors
    /// [`Kind::Protocol`] when the compressed body was cut short.
    pub(crate) fn finish(&self, unconsumed: usize) -> Result<(), Error> {
        let whole = matches!(self.wrap, Wrap::Header | Wrap::Member | Wrap::End);
        if whole && self.held.is_empty() && unconsumed == 0 {
            Ok(())
        } else {
            Err(bad("truncated compressed body"))
        }
    }

    /// The length of the wrapper header at the front of `input` (a zlib header is left for
    /// the inflater), or `None` while it is incomplete.
    fn header(&mut self, input: &[u8]) -> Result<Option<usize>, Error> {
        let length = match self.coding {
            Coding::Deflate => match *input {
                [cmf, flg, ..] => {
                    self.zlib = cmf & 0x0f == 8 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0;
                    if self.zlib && flg & 0x20 != 0 {
                        return Err(bad("zlib preset dictionary"));
                    }
                    Some(0)
                }
                _ => None,
            },
            Coding::Gzip => gzip_header(input)?,
        };
        if length.is_none() && input.len() > MAX_GZIP_HEADER {
            return Err(bad("compressed body header too long"));
        }
        Ok(length)
    }
}

/// The length of a complete gzip member header at the front of `d` (RFC 1952 §2.3).
fn gzip_header(d: &[u8]) -> Result<Option<usize>, Error> {
    let Some(&[id1, id2, method, flags, ..]) = d.first_chunk::<10>() else {
        return Ok(None);
    };
    if (id1, id2, method) != (0x1f, 0x8b, 8) {
        return Err(bad("not gzip"));
    }
    if flags & 0xe0 != 0 {
        return Err(bad("reserved gzip flags"));
    }
    let mut at = 10;
    if flags & 0x04 != 0 {
        let Some(&[lo, hi]) = d.get(at..).and_then(<[u8]>::first_chunk::<2>) else {
            return Ok(None);
        };
        at += 2 + usize::from(u16::from_le_bytes([lo, hi]));
    }
    for name_or_comment in [0x08, 0x10] {
        if flags & name_or_comment != 0 {
            let Some(nul) = d.get(at..).and_then(|r| memchr::memchr(0, r)) else {
                return Ok(None);
            };
            at += nul + 1;
        }
    }
    if flags & 0x02 != 0 {
        at += 2;
    }
    Ok((d.len() >= at).then_some(at))
}

#[cfg(test)]
mod tests {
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

    /// The reference driver: `input` arrives `split` bytes at a time, each step is given
    /// `credit` and must stay within it; unconsumed input is kept for the next step.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "a test driver: its asserts are the test"
    )]
    fn inflate(
        coding: Coding,
        input: &[u8],
        split: usize,
        credit: usize,
    ) -> Result<Vec<u8>, Error> {
        let mut z = Inflater::new(coding);
        let (mut buf, mut out) = (Vec::new(), Vec::new());
        for chunk in input.chunks(split.max(1)) {
            buf.extend_from_slice(chunk);
            loop {
                let mut got = BytesMut::new();
                let (used, _) = z.step(&buf, credit, &mut got)?;
                assert!(
                    got.len() <= credit,
                    "{} bytes over a credit of {credit}",
                    got.len()
                );
                buf.drain(..used);
                out.extend_from_slice(&got);
                if used == 0 && got.is_empty() {
                    break;
                }
            }
        }
        z.finish(buf.len())?;
        Ok(out)
    }

    /// `gzip.compress(b"hello hello hello hello\n", mtime=0)`
    const GZ: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9,
        0x57, 0xc8, 0x40, 0x27, 0xb9, 0x00, 0x00, 0x88, 0x59, 0x0b, 0x18, 0x00, 0x00, 0x00,
    ];
    const GZ_TEXT: &[u8] = b"hello hello hello hello\n";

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

    /// A gzip member of stored blocks: no deflate encoder needed for the wrapper tests.
    fn gzip_stored(payload: &[u8], flags: u8, extra: &[u8]) -> Vec<u8> {
        let mut g = vec![0x1f, 0x8b, 8, flags, 0, 0, 0, 0, 0, 255];
        g.extend_from_slice(extra);
        g.extend_from_slice(&[1, payload.len() as u8, 0, !(payload.len() as u8), 0xff]);
        g.extend_from_slice(payload);
        g.extend_from_slice(&crc32(0, payload).to_le_bytes());
        g.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        g
    }

    #[test]
    fn picks_the_coding() {
        let h = |pairs: &[(&str, &str)]| Headers::try_from(pairs).expect("headers");
        assert_eq!(
            coding(&h(&[("content-encoding", " GZIP ")])),
            Some(Coding::Gzip)
        );
        assert_eq!(
            coding(&h(&[("content-encoding", "x-gzip")])),
            Some(Coding::Gzip)
        );
        assert_eq!(
            coding(&h(&[("content-encoding", "Deflate")])),
            Some(Coding::Deflate)
        );
        for none in [
            &[][..],
            &[("content-encoding", "br")],
            &[("content-encoding", "identity")],
            &[("content-encoding", "gzip, br")],
            &[("content-encoding", "gzip"), ("content-encoding", "gzip")],
        ] {
            assert_eq!(coding(&h(none)), None, "{none:?}");
        }
    }

    #[test]
    fn checksums() {
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xcbf4_3926, "continued");
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn zlib_dynamic_any_split_and_credit() {
        let text = dynamic_text();
        for split in 1..=ZLIB_DYNAMIC.len() {
            assert_eq!(
                inflate(Coding::Deflate, ZLIB_DYNAMIC, split, usize::MAX).expect("decode"),
                text,
                "split {split}"
            );
        }
        for credit in [1, 2, 7, 100, 4096] {
            assert_eq!(
                inflate(Coding::Deflate, ZLIB_DYNAMIC, 64, credit).expect("decode"),
                text,
                "credit {credit}"
            );
        }
        let mut corrupt = ZLIB_DYNAMIC.to_vec();
        corrupt[40] ^= 0x10;
        assert!(inflate(Coding::Deflate, &corrupt, 64, usize::MAX).is_err());
        let mut bad_adler = ZLIB_DYNAMIC.to_vec();
        *bad_adler.last_mut().expect("last") ^= 1;
        assert!(
            inflate(Coding::Deflate, &bad_adler, 64, usize::MAX).is_err(),
            "Adler-32"
        );
    }

    #[test]
    fn gzip_fixed_block_any_split_and_credit() {
        for split in 1..=GZ.len() {
            assert_eq!(
                inflate(Coding::Gzip, GZ, split, usize::MAX).expect("decode"),
                GZ_TEXT,
                "split {split}"
            );
        }
        for credit in [1, 5, 23] {
            assert_eq!(
                inflate(Coding::Gzip, GZ, 3, credit).expect("decode"),
                GZ_TEXT,
                "credit {credit}"
            );
        }
        let mut bad_crc = GZ.to_vec();
        bad_crc[GZ.len() - 8] ^= 1;
        assert!(inflate(Coding::Gzip, &bad_crc, 7, usize::MAX).is_err());
        let mut bad_len = GZ.to_vec();
        bad_len[GZ.len() - 1] ^= 1;
        assert!(inflate(Coding::Gzip, &bad_len, 7, usize::MAX).is_err());
    }

    /// A body with no bytes at all (a chunked body that ends at once) is empty, whatever its coding.
    #[test]
    fn an_empty_encoded_body_is_empty() {
        for coding in [Coding::Gzip, Coding::Deflate] {
            assert_eq!(inflate(coding, &[], 4, usize::MAX).unwrap(), b"");
        }
    }

    #[test]
    fn truncation_is_an_error() {
        for cut in 1..GZ.len() {
            assert!(
                inflate(Coding::Gzip, &GZ[..cut], 4, usize::MAX).is_err(),
                "gzip cut at {cut}"
            );
        }
        for cut in [1, 2, 10, ZLIB_DYNAMIC.len() - 1] {
            assert!(
                inflate(Coding::Deflate, &ZLIB_DYNAMIC[..cut], 9, usize::MAX).is_err(),
                "zlib cut at {cut}"
            );
        }
    }

    /// Members back to back are one body, in any split; a second one cut short is truncation.
    #[test]
    fn gzip_members_concatenate() {
        let two = [GZ, GZ].concat();
        let text = GZ_TEXT.repeat(2);
        for split in 1..=two.len() {
            assert_eq!(
                inflate(Coding::Gzip, &two, split, usize::MAX).expect("decode"),
                text,
                "split {split}"
            );
        }
        assert!(
            inflate(Coding::Gzip, &two[..two.len() - 3], 5, usize::MAX).is_err(),
            "second cut"
        );
        let mut bad = two;
        let at = bad.len() - 8;
        bad[at] ^= 1;
        assert!(
            inflate(Coding::Gzip, &bad, 9, usize::MAX).is_err(),
            "second member's checksum"
        );
    }

    #[test]
    fn trailing_garbage_is_an_error() {
        for garbage in [&b"\n"[..], b"\n\n", b"\x1f", b"\x1f\x00", b"junk"] {
            let gz = [GZ, garbage].concat();
            assert!(
                inflate(Coding::Gzip, &gz, 4, usize::MAX).is_err(),
                "gzip + {garbage:?}"
            );
        }
        let mut z = ZLIB_DYNAMIC.to_vec();
        z.push(0);
        assert!(
            inflate(Coding::Deflate, &z, 4, usize::MAX).is_err(),
            "zlib + a byte"
        );
    }

    #[test]
    fn gzip_header_fields() {
        let payload = b"stored";
        // FEXTRA, FNAME, FCOMMENT, FHCRC together.
        let mut extra = vec![3, 0, 1, 2, 3];
        extra.extend_from_slice(b"name\0comment\0");
        extra.extend_from_slice(&[0xab, 0xcd]);
        let gz = gzip_stored(payload, 0x04 | 0x08 | 0x10 | 0x02, &extra);
        for split in 1..=gz.len() {
            assert_eq!(
                inflate(Coding::Gzip, &gz, split, usize::MAX).expect("decode"),
                payload,
                "split {split}"
            );
        }
        let reserved = gzip_stored(payload, 0x20, &[]);
        assert!(inflate(Coding::Gzip, &reserved, 5, usize::MAX).is_err());
        assert!(
            inflate(Coding::Gzip, b"\x1f\x8b\x07\0\0\0\0\0\0\xff", 5, usize::MAX).is_err(),
            "method"
        );
        assert!(inflate(Coding::Gzip, b"plain text, not gzip", 5, usize::MAX).is_err());
        // A header that never ends stops at the bound, not at memory.
        let mut z = Inflater::new(Coding::Gzip);
        let mut endless = vec![0x1f, 0x8b, 8, 0x08, 0, 0, 0, 0, 0, 255];
        endless.resize(MAX_GZIP_HEADER + 11, b'a');
        assert!(z.step(&endless, 1, &mut BytesMut::new()).is_err());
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
            assert_eq!(
                inflate(Coding::Deflate, &z, split, usize::MAX).expect("zlib"),
                payload
            );
        }
        assert_eq!(
            inflate(Coding::Deflate, &raw, 3, usize::MAX).expect("raw"),
            payload
        );
        z[1] |= 0x20;
        assert!(
            inflate(Coding::Deflate, &z, 3, usize::MAX).is_err(),
            "zlib header with FDICT"
        );
    }

    /// Long back-references across calls: a fixed-Huffman block of a repeating 7-byte
    /// pattern, its window carried between steps and past the window size.
    #[test]
    fn back_references_cross_steps() {
        let pattern: Vec<u8> = (0..70_000u32)
            .map(|i| b"abcdefg"[(i % 7) as usize])
            .collect();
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
        w.code(0, 7); // end of block
        let mut z = vec![0x78, 0xda];
        z.append(&mut w.finish());
        z.extend_from_slice(&adler32(&pattern).to_be_bytes());
        for (split, credit) in [
            (1, usize::MAX),
            (3, 1000),
            (1000, 1),
            (z.len(), 40_000),
            (z.len(), usize::MAX),
        ] {
            assert_eq!(
                inflate(Coding::Deflate, &z, split, credit).expect("decode"),
                pattern,
                "{split} {credit}"
            );
        }
    }

    /// `n` zeros as one fixed-Huffman DEFLATE block (~1/200 the size).
    fn zeros(n: usize) -> Vec<u8> {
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

    /// A zip bomb (8 MiB from ~40 KiB, in one read) never outgrows the credit: each step
    /// yields at most it, the rest waits in the window, and the total is exact.
    #[test]
    fn a_bomb_is_bounded_by_the_credit() {
        const OUT: usize = 8 << 20;
        const CREDIT: usize = 64 * 1024;
        let bomb = zeros(OUT);
        let mut z = Inflater::new(Coding::Deflate);
        let (mut total, mut used_all, mut steps) = (0, 0, 0);
        loop {
            let mut out = BytesMut::new();
            let (used, done) = z.step(&bomb[used_all..], CREDIT, &mut out).expect("decode");
            assert!(out.len() <= CREDIT, "a {}-byte step", out.len());
            assert!(out.iter().all(|&b| b == 0));
            (total, used_all, steps) = (total + out.len(), used_all + used, steps + 1);
            if done {
                break;
            }
            assert!(steps < OUT / CREDIT * 4 + 64, "no progress");
        }
        assert_eq!((total, used_all), (OUT, bomb.len()));
        assert!(steps >= OUT / CREDIT, "{steps} steps");
        z.finish(0).expect("complete");
        // No credit, no output, no input taken: nothing is lost by waiting.
        let mut out = BytesMut::new();
        let step = Inflater::new(Coding::Deflate)
            .step(&bomb, 0, &mut out)
            .expect("zero credit");
        assert_eq!((step, out.len()), ((0, false), 0));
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
            self.put(code.reverse_bits() >> (32 - len), len);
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
            let mut input: Vec<u8> = (0..rnd() % 48).map(|_| rnd() as u8).collect();
            if i % 2 == 0 && input.len() > 10 {
                input[..10].copy_from_slice(&GZ[..10]);
            }
            let coding = if i % 3 == 0 {
                Coding::Deflate
            } else {
                Coding::Gzip
            };
            let _ = inflate(
                coding,
                &input,
                (rnd() % 9) as usize + 1,
                (rnd() % 5) as usize + 1,
            );
        }
    }
}
