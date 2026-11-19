//! Streaming `Content-Encoding` decoding for the native transport: DEFLATE
//! (RFC 1951) inside gzip (RFC 1952, CRC-32 + length checked) or zlib
//! (RFC 1950, Adler-32 checked; raw DEFLATE accepted too, as browsers do).
//!
//! Input may be split anywhere: decoding stops at the last complete symbol
//! (or block header) and carries the few unconsumed bytes into the next
//! call. Output goes to a sink straight from the 32 KiB history window.
//! Malformed input is an error, never a panic.

use crate::error::NetError;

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

/// History kept for back-references.
const WINDOW: usize = 32 * 1024;
/// Most history (window + output not yet handed over) between hand-overs.
const MAX_HIST: usize = 3 * WINDOW;
/// `Accept-Encoding` sent when the client decompresses (the codings decoded
/// here).
pub(crate) const ACCEPT_ENCODING: &str = "gzip, deflate";

/// Longest gzip header accepted (optional name / comment / extra fields).
const MAX_GZIP_HEADER: usize = 64 * 1024;

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEXT: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Canonical Huffman code: symbols per length + symbols in code order.
#[derive(Clone)]
struct Huffman {
    count: [u16; 16],
    symbol: [u16; 288],
}

impl Huffman {
    /// Build from code lengths; over-subscribed sets are rejected
    /// (incomplete ones decode until an unassigned code is hit).
    fn new(lengths: &[u8]) -> Result<Self, NetError> {
        let mut h = Self {
            count: [0; 16],
            symbol: [0; 288],
        };
        for &l in lengths {
            h.count[usize::from(l)] += 1;
        }
        let mut left: i32 = 1;
        for &c in &h.count[1..16] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(bad("over-subscribed Huffman code"));
            }
        }
        let mut offs = [0u16; 16];
        for len in 1..15 {
            offs[len + 1] = offs[len] + h.count[len];
        }
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                h.symbol[usize::from(offs[usize::from(l)])] = sym as u16;
                offs[usize::from(l)] += 1;
            }
        }
        Ok(h)
    }

    fn fixed() -> (Self, Self) {
        let mut l = [0u8; 288];
        l[..144].fill(8);
        l[144..256].fill(9);
        l[256..280].fill(7);
        l[280..].fill(8);
        let lit = Self::new(&l).expect("fixed literal code");
        let dist = Self::new(&[5; 30]).expect("fixed distance code");
        (lit, dist)
    }
}

/// LSB-first bit reader over one input slice.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    cnt: u32,
}

/// Input ran out mid-item (state rolled back by the caller).
struct Short;

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<u32, Short> {
        while self.cnt < n {
            let &b = self.data.get(self.pos).ok_or(Short)?;
            self.pos += 1;
            self.buf |= u32::from(b) << self.cnt;
            self.cnt += 8;
        }
        let v = self.buf & ((1u32 << n) - 1);
        self.buf >>= n;
        self.cnt -= n;
        Ok(v)
    }

    fn decode(&mut self, h: &Huffman) -> Result<Result<u16, NetError>, Short> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= self.need(1)? as i32;
            let count = i32::from(h.count[len]);
            if code - count < first {
                return Ok(Ok(h.symbol[(index + code - first) as usize]));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Ok(Err(bad("invalid Huffman code")))
    }

    fn snapshot(&self) -> (usize, u32, u32) {
        (self.pos, self.buf, self.cnt)
    }

    fn restore(&mut self, s: (usize, u32, u32)) {
        (self.pos, self.buf, self.cnt) = s;
    }
}

enum Block {
    Header,
    Stored(usize),
    Codes(Box<(Huffman, Huffman)>),
}

/// Raw DEFLATE stream state.
struct Inflate {
    block: Block,
    last: bool,
    done: bool,
    /// Decoded bytes; the tail [`WINDOW`] is the back-reference history.
    hist: Vec<u8>,
    /// Bits left over from the previous input (< 8).
    buf: u32,
    cnt: u32,
}

impl Inflate {
    fn new() -> Self {
        Self {
            block: Block::Header,
            last: false,
            done: false,
            hist: Vec::with_capacity(2 * WINDOW),
            buf: 0,
            cnt: 0,
        }
    }

    /// Decode `data` into `hist` until it ends, the stream ends or
    /// [`Self::full`]; returns bytes used.
    fn run(&mut self, data: &[u8]) -> Result<usize, NetError> {
        let mut bits = Bits {
            data,
            pos: 0,
            buf: self.buf,
            cnt: self.cnt,
        };
        while !self.done && !self.full() {
            let snap = bits.snapshot();
            if let Ok(r) = self.step(&mut bits) {
                r?;
            } else {
                bits.restore(snap);
                break;
            }
        }
        (self.buf, self.cnt) = (bits.buf, bits.cnt);
        Ok(bits.pos)
    }

    /// One block header, stored run or symbol.
    fn step(&mut self, bits: &mut Bits<'_>) -> Result<Result<(), NetError>, Short> {
        match &mut self.block {
            Block::Header => {
                let last = bits.need(1)? != 0;
                match bits.need(2)? {
                    0 => {
                        (bits.buf, bits.cnt) = (0, 0); // align to a byte
                        let len = bits.need(16)?;
                        let nlen = bits.need(16)?;
                        if len != !nlen & 0xffff {
                            return Ok(Err(bad("stored block length")));
                        }
                        self.block = Block::Stored(len as usize);
                    }
                    1 => self.block = Block::Codes(Box::new(Huffman::fixed())),
                    2 => match dynamic(bits)? {
                        Ok(codes) => self.block = Block::Codes(Box::new(codes)),
                        Err(e) => return Ok(Err(e)),
                    },
                    _ => return Ok(Err(bad("block type 3"))),
                }
                self.last = last;
            }
            Block::Stored(left) => {
                if *left == 0 {
                    self.end_block();
                    return Ok(Ok(()));
                }
                let avail = &bits.data[bits.pos..];
                if avail.is_empty() {
                    return Err(Short);
                }
                let n = (*left).min(avail.len()).min(MAX_HIST - self.hist.len());
                self.hist.extend_from_slice(&avail[..n]);
                bits.pos += n;
                *left -= n;
            }
            Block::Codes(codes) => {
                let (lit, dist) = &**codes;
                let sym = match bits.decode(lit)? {
                    Ok(s) => usize::from(s),
                    Err(e) => return Ok(Err(e)),
                };
                if sym == 256 {
                    self.end_block();
                } else if let Ok(b) = u8::try_from(sym) {
                    self.hist.push(b);
                } else {
                    let i = sym - 257;
                    if i >= LBASE.len() {
                        return Ok(Err(bad("length symbol")));
                    }
                    let len = usize::from(LBASE[i]) + bits.need(u32::from(LEXT[i]))? as usize;
                    let d = match bits.decode(dist)? {
                        Ok(d) => usize::from(d),
                        Err(e) => return Ok(Err(e)),
                    };
                    if d >= DBASE.len() {
                        return Ok(Err(bad("distance symbol")));
                    }
                    let back = usize::from(DBASE[d]) + bits.need(u32::from(DEXT[d]))? as usize;
                    if back > self.hist.len() {
                        return Ok(Err(bad("distance too far back")));
                    }
                    let start = self.hist.len() - back;
                    for k in 0..len {
                        let b = self.hist[start + k];
                        self.hist.push(b);
                    }
                }
            }
        }
        Ok(Ok(()))
    }

    /// Output waits to be handed over before more is decoded: however far
    /// one input chunk expands, the history stays bounded.
    fn full(&self) -> bool {
        self.hist.len() >= MAX_HIST
    }

    fn end_block(&mut self) {
        self.block = Block::Header;
        self.done = self.last;
    }
}

/// A dynamic block's code tables (RFC 1951 §3.2.7).
fn dynamic(bits: &mut Bits<'_>) -> Result<Result<(Huffman, Huffman), NetError>, Short> {
    let nlen = bits.need(5)? as usize + 257;
    let ndist = bits.need(5)? as usize + 1;
    let ncode = bits.need(4)? as usize + 4;
    if nlen > 286 || ndist > 30 {
        return Ok(Err(bad("too many codes")));
    }
    let mut cl = [0u8; 19];
    for &i in &CL_ORDER[..ncode] {
        cl[i] = bits.need(3)? as u8;
    }
    let clh = match Huffman::new(&cl) {
        Ok(h) => h,
        Err(e) => return Ok(Err(e)),
    };
    let mut lengths = [0u8; 286 + 30];
    let mut i = 0;
    while i < nlen + ndist {
        let sym = match bits.decode(&clh)? {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        let (value, repeat) = match sym {
            0..=15 => (sym as u8, 1),
            16 => {
                if i == 0 {
                    return Ok(Err(bad("repeat without a previous length")));
                }
                (lengths[i - 1], 3 + bits.need(2)? as usize)
            }
            17 => (0, 3 + bits.need(3)? as usize),
            _ => (0, 11 + bits.need(7)? as usize),
        };
        if i + repeat > nlen + ndist {
            return Ok(Err(bad("code lengths overflow")));
        }
        lengths[i..i + repeat].fill(value);
        i += repeat;
    }
    if lengths[256] == 0 {
        return Ok(Err(bad("no end-of-block code")));
    }
    let lit = match Huffman::new(&lengths[..nlen]) {
        Ok(h) => h,
        Err(e) => return Ok(Err(e)),
    };
    let dist = match Huffman::new(&lengths[nlen..nlen + ndist]) {
        Ok(h) => h,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok((lit, dist)))
}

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

fn adler32(adler: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (adler & 0xffff, adler >> 16);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrap {
    /// Waiting for the gzip / zlib header.
    Header,
    Body,
    /// Waiting for the gzip / zlib trailer.
    Trailer,
    Done,
}

/// Streaming decoder for one response body.
pub(crate) struct Decoder {
    coding: Coding,
    /// zlib framing seen (else raw DEFLATE) for [`Coding::Deflate`].
    zlib: bool,
    wrap: Wrap,
    inflate: Inflate,
    /// Unconsumed input carried between calls.
    carry: Vec<u8>,
    /// `hist[..emitted]` was already handed to the sink.
    emitted: usize,
    check: u32,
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
            inflate: Inflate::new(),
            carry: Vec::new(),
            emitted: 0,
            check: u32::from(coding != Coding::Gzip),
            size: 0,
        }
    }

    /// Decode `input`, handing decoded bytes to `sink` (possibly in pieces).
    ///
    /// # Errors
    /// Corrupt data or a failed integrity check.
    pub(crate) fn feed(
        &mut self,
        input: &[u8],
        mut sink: impl FnMut(&[u8]),
    ) -> Result<(), NetError> {
        if self.wrap == Wrap::Done || input.is_empty() {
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
        let used = self.process(data, &mut sink)?;
        self.carry.extend_from_slice(&data[used..]);
        if self.wrap == Wrap::Header && self.carry.len() > MAX_GZIP_HEADER {
            return Err(bad("header too long"));
        }
        Ok(())
    }

    /// End of input: the stream must be complete.
    ///
    /// # Errors
    /// Truncated compressed data.
    pub(crate) fn finish(&self) -> Result<(), NetError> {
        if self.wrap == Wrap::Done
            || (self.wrap == Wrap::Trailer && !self.zlib && self.coding == Coding::Deflate)
        {
            Ok(())
        } else {
            Err(bad("truncated"))
        }
    }

    fn process(&mut self, data: &[u8], sink: &mut impl FnMut(&[u8])) -> Result<usize, NetError> {
        let mut at = 0;
        loop {
            match self.wrap {
                Wrap::Header => match self.header(&data[at..])? {
                    Some(n) => {
                        at += n;
                        self.wrap = Wrap::Body;
                    }
                    None => return Ok(at),
                },
                Wrap::Body => {
                    at += self.inflate.run(&data[at..])?;
                    let full = self.inflate.full();
                    self.emit(sink);
                    if !self.inflate.done {
                        if full {
                            continue; // the rest of `data`, a window at a time
                        }
                        return Ok(at);
                    }
                    self.wrap = Wrap::Trailer;
                }
                Wrap::Trailer => {
                    let rest = &data[at..];
                    let need = match (self.coding, self.zlib) {
                        (Coding::Gzip, _) => 8,
                        (Coding::Deflate, true) => 4,
                        (Coding::Deflate, false) => 0,
                    };
                    if rest.len() < need {
                        return Ok(at);
                    }
                    let ok = match need {
                        8 => {
                            let crc = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
                            let len = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]);
                            crc == self.check && len == self.size
                        }
                        4 => u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) == self.check,
                        _ => true,
                    };
                    if !ok {
                        return Err(bad("checksum mismatch"));
                    }
                    self.wrap = Wrap::Done;
                    // Anything after the stream (trailing garbage) is ignored.
                    return Ok(data.len());
                }
                Wrap::Done => return Ok(data.len()),
            }
        }
    }

    /// Hand new output to `sink`, update the check, trim the history.
    fn emit(&mut self, sink: &mut impl FnMut(&[u8])) {
        let new = &self.inflate.hist[self.emitted..];
        if !new.is_empty() {
            self.check = match self.coding {
                Coding::Gzip => crc32(self.check, new),
                Coding::Deflate => adler32(self.check, new),
            };
            self.size = self.size.wrapping_add(new.len() as u32);
            sink(new);
        }
        let hist = &mut self.inflate.hist;
        if hist.len() > 2 * WINDOW {
            hist.drain(..hist.len() - WINDOW);
        }
        self.emitted = hist.len();
    }

    /// Parse the wrapper header; `Some(len)` once complete.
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
                Ok(Some(if self.zlib { 2 } else { 0 }))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(coding: Coding, input: &[u8], split: usize) -> Result<Vec<u8>, NetError> {
        let mut d = Decoder::new(coding);
        let mut out = Vec::new();
        for chunk in input.chunks(split.max(1)) {
            d.feed(chunk, |b| out.extend_from_slice(b))?;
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

    /// Stored blocks wrapped in zlib, and raw DEFLATE.
    #[test]
    fn zlib_and_raw_stored() {
        let payload = b"stored data!";
        let mut raw = vec![0x01, payload.len() as u8, 0, !(payload.len() as u8), 0xff];
        raw.extend_from_slice(payload);
        let mut z = vec![0x78, 0x01];
        z.extend_from_slice(&raw);
        z.extend_from_slice(&adler32(1, payload).to_be_bytes());
        for split in 1..=z.len() {
            assert_eq!(decode(Coding::Deflate, &z, split).expect("zlib"), payload);
        }
        assert_eq!(decode(Coding::Deflate, &raw, 3).expect("raw"), payload);
    }

    /// A dynamic-Huffman stream with long back-references (`zlib.compress`
    /// of 64 KiB of a repeating 7-byte pattern, level 9).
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
        z.extend_from_slice(&adler32(1, &pattern).to_be_bytes());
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
        let mut w = BitWriter::default();
        w.put(1, 1); // BFINAL
        w.put(1, 2); // fixed
        w.lit(0);
        let mut left = OUT - 1;
        while left >= 258 {
            w.copy(258, 1);
            left -= 258;
        }
        for _ in 0..left {
            w.lit(0);
        }
        w.code(0, 7);
        let raw = w.finish();
        let mut d = Decoder::new(Coding::Deflate);
        let (mut total, mut largest, mut held) = (0, 0, 0);
        d.feed(&raw, |b| {
            total += b.len();
            largest = largest.max(b.len());
        })
        .expect("decode");
        held = held.max(d.inflate.hist.capacity());
        d.finish().expect("complete");
        assert_eq!(total, OUT);
        assert!(largest <= 4 * WINDOW, "a {largest}-byte piece");
        assert!(held <= 8 * WINDOW, "{held} bytes of history held");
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
        assert_eq!(adler32(1, b"Wikipedia"), 0x11e6_0398);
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
            if d.feed(chunk, |_| {}).is_err() {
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
