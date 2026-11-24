//! HPACK (RFC 7541): a full decoder (static + dynamic table, Huffman) and a stateless
//! encoder (literals without indexing; static-table indices where a field has one), so the
//! encoder needs no table and the peer's `SETTINGS_HEADER_TABLE_SIZE` cannot cost memory here.
//!
//! The Huffman code is canonical, so it is rebuilt from code lengths alone (257 bytes) and
//! decoded with the per-length count method.
//!
//! The QPACK codec reuses the primitives ([`integer`], [`encode_integer`], [`huffman_decode`])
//! and the header-list validation ([`Name`], [`Block`], [`connection_specific`]).
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the h2 connection and the QPACK codec use it next"
    )
)]

use std::{collections::VecDeque, str};

use bytes::Bytes;

use crate::{Error, Headers, Kind, Method, headers::CREDENTIALS};

const fn bad(what: &'static str) -> Error {
    Error::new(Kind::Protocol, what)
}

/// RFC 7541 Appendix A.
const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// Huffman code lengths of symbols 0..=255 (RFC 7541 Appendix B); EOS = 30.
const HUFFMAN_LENGTHS: [u8; 256] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5,
    5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6,
    6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22,
    23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22,
    21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20,
    22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19,
    21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22,
    22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
];

const EOS: u16 = 256;

/// Canonical decode tables: symbols per length, symbols in code order.
struct Huffman {
    count: [u16; 31],
    symbol: [u16; 257],
}

const HUFFMAN: Huffman = {
    let mut count = [0u16; 31];
    let mut i = 0;
    while i < 256 {
        count[HUFFMAN_LENGTHS[i] as usize] += 1;
        i += 1;
    }
    count[30] += 1; // EOS
    let mut offs = [0u16; 31];
    let mut l = 1;
    while l < 30 {
        offs[l + 1] = offs[l] + count[l];
        l += 1;
    }
    let mut symbol = [0u16; 257];
    let mut s = 0;
    while s < 257 {
        let len = if s == 256 {
            30
        } else {
            HUFFMAN_LENGTHS[s] as usize
        };
        symbol[offs[len] as usize] = s as u16;
        offs[len] += 1;
        s += 1;
    }
    Huffman { count, symbol }
};

/// Decode a Huffman string (RFC 7541 §5.2): padding must be < 8 bits of the EOS prefix (all
/// ones); an encoded EOS is an error.
pub(super) fn huffman_decode(src: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    let h = &HUFFMAN;
    let (mut code, mut first, mut index, mut len) = (0i32, 0i32, 0i32, 0usize);
    // Bits consumed since the last symbol, all ones so far.
    let mut ones = true;
    for &byte in src {
        for k in (0..8).rev() {
            let bit = i32::from((byte >> k) & 1);
            code |= bit;
            ones &= bit == 1;
            len += 1;
            let count = i32::from(h.count[len]);
            if code - count < first {
                let sym = h.symbol[(index + code - first) as usize];
                if sym == EOS {
                    return Err(bad("hpack: EOS in Huffman string"));
                }
                out.push(sym as u8);
                (code, first, index, len, ones) = (0, 0, 0, 0, true);
                continue;
            }
            if len == 30 {
                return Err(bad("hpack: invalid Huffman code"));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
    }
    if len > 7 || !ones {
        return Err(bad("hpack: invalid Huffman padding"));
    }
    Ok(())
}

/// Prefix integer (RFC 7541 §5.1) at `b[*at..]` with an `n`-bit prefix.
pub(super) fn integer(b: &[u8], at: &mut usize, n: u32) -> Result<usize, Error> {
    let max = (1usize << n) - 1;
    let first = *b.get(*at).ok_or(bad("hpack: truncated integer"))?;
    *at += 1;
    let mut v = usize::from(first) & max;
    if v < max {
        return Ok(v);
    }
    let mut shift = 0u32;
    loop {
        let byte = *b.get(*at).ok_or(bad("hpack: truncated integer"))?;
        *at += 1;
        if shift > 28 {
            return Err(bad("hpack: integer overflow"));
        }
        v += usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

pub(super) fn encode_integer(out: &mut Vec<u8>, flags: u8, n: u32, mut v: usize) {
    let max = (1usize << n) - 1;
    if v < max {
        out.push(flags | v as u8);
        return;
    }
    out.push(flags | max as u8);
    v -= max;
    while v >= 128 {
        out.push((v % 128) as u8 | 0x80);
        v /= 128;
    }
    out.push(v as u8);
}

/// Dynamic table entry overhead (RFC 7541 §4.1).
const ENTRY_OVERHEAD: usize = 32;

/// A field name: pseudo-headers (`:status`) are not header names.
#[derive(Clone, Debug)]
pub(super) enum Name {
    Pseudo(Bytes),
    /// A lower-case name (not yet checked against the token grammar: [`Headers`] does that).
    Header(Bytes),
    /// Not a valid HTTP/2 field name: kept (the table stays in sync), but a block using it is
    /// malformed.
    Invalid(Bytes),
}

impl Name {
    fn len(&self) -> usize {
        let (Self::Pseudo(b) | Self::Header(b) | Self::Invalid(b)) = self;
        b.len()
    }

    /// From wire bytes: lowercase only (RFC 9113 §8.2.1).
    pub(super) fn parse(raw: Bytes) -> Self {
        if raw.is_empty() || raw.iter().any(u8::is_ascii_uppercase) {
            Self::Invalid(raw)
        } else if raw[0] == b':' {
            Self::Pseudo(raw)
        } else {
            Self::Header(raw)
        }
    }
}

/// HPACK decoder state for one connection.
pub(crate) struct Decoder {
    /// Values stay raw: an invalid one still occupies its entry.
    table: VecDeque<(Name, Bytes)>,
    size: usize,
    /// Current limit (≤ `max`, set by dynamic table size updates).
    limit: usize,
    /// Our advertised `SETTINGS_HEADER_TABLE_SIZE`.
    max: usize,
    scratch: Vec<u8>,
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("entries", &self.table.len())
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// A decoded response header block.
#[derive(Debug, Default)]
pub(crate) struct Block {
    pub status: Option<u16>,
    pub headers: Headers,
}

impl Block {
    /// Add one decoded field; `Err` names what makes the list malformed.
    pub(super) fn add(&mut self, name: Name, value: &[u8]) -> Result<(), &'static str> {
        let name = match name {
            Name::Header(h) => h,
            Name::Invalid(_) => return Err("header name"),
            Name::Pseudo(p) => {
                if self.headers.iter().len() != 0 || &p[..] != b":status" || self.status.is_some() {
                    return Err("unexpected pseudo-header");
                }
                let digits = value.len() == 3 && value.iter().all(u8::is_ascii_digit);
                let s = digits.then(|| value.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0')));
                self.status = Some(s.filter(|s| *s >= 100).ok_or(":status")?);
                return Ok(());
            }
        };
        let name = str::from_utf8(&name).map_err(|_| "header name")?;
        let value = str::from_utf8(value).map_err(|_| "header value")?;
        if connection_specific(name) || (name == "te" && value != "trailers") {
            return Err("connection-specific header");
        }
        self.headers.append(name, value).map_err(|e| match e.ctx {
            "header name" => "header name",
            _ => "header value",
        })
    }
}

/// Headers HTTP/2 forbids (RFC 9113 §8.2.2).
pub(super) fn connection_specific(name: &str) -> bool {
    matches!(
        name,
        "connection" | "transfer-encoding" | "upgrade" | "keep-alive" | "proxy-connection"
    )
}

impl Decoder {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            table: VecDeque::new(),
            size: 0,
            limit: max,
            max,
            scratch: Vec::new(),
        }
    }

    fn evict(&mut self) {
        while self.size > self.limit {
            let Some((n, v)) = self.table.pop_back() else {
                break;
            };
            self.size -= n.len() + v.len() + ENTRY_OVERHEAD;
        }
    }

    fn insert(&mut self, name: Name, value: Bytes) {
        let sz = name.len() + value.len() + ENTRY_OVERHEAD;
        if sz > self.limit {
            self.table.clear();
            self.size = 0;
            return;
        }
        self.size += sz;
        self.table.push_front((name, value));
        self.evict();
    }

    /// `(name, value)` at 1-based `index` (static then dynamic).
    fn entry(&self, index: usize) -> Result<(Name, Bytes), Error> {
        match index {
            0 => Err(bad("hpack: index 0")),
            1..=61 => {
                let (n, v) = STATIC[index - 1];
                let n = Bytes::from_static(n.as_bytes());
                let name = if n[0] == b':' {
                    Name::Pseudo(n)
                } else {
                    Name::Header(n)
                };
                Ok((name, Bytes::from_static(v.as_bytes())))
            }
            _ => (self.table.get(index - 62).cloned()).ok_or(bad("hpack: index out of range")),
        }
    }

    fn string(&mut self, b: &[u8], at: &mut usize) -> Result<Bytes, Error> {
        let huff = b.get(*at).is_some_and(|x| x & 0x80 != 0);
        let len = integer(b, at, 7)?;
        let raw = (b.get(*at..at.checked_add(len).ok_or(bad("hpack: length"))?))
            .ok_or(bad("hpack: truncated string"))?;
        *at += len;
        if huff {
            self.scratch.clear();
            huffman_decode(raw, &mut self.scratch)?;
            Ok(Bytes::copy_from_slice(&self.scratch))
        } else {
            Ok(Bytes::copy_from_slice(raw))
        }
    }

    /// Decode a complete header block; `max_list` bounds the decoded size. A malformed header
    /// list (`Ok(Err)`: a stream error) is still decoded to its end, so the dynamic table stays
    /// in sync.
    ///
    /// # Errors
    /// [`Kind::Protocol`]: a compression error (connection-fatal).
    pub(crate) fn decode(
        &mut self,
        b: &[u8],
        max_list: usize,
    ) -> Result<Result<Block, Error>, Error> {
        let mut out = Block::default();
        let mut at = 0;
        let mut list = 0usize;
        let mut malformed = None;
        while at < b.len() {
            let x = b[at];
            let (name, value) = if x & 0x80 != 0 {
                let i = integer(b, &mut at, 7)?;
                self.entry(i)?
            } else if x & 0xe0 == 0x20 {
                // Dynamic table size update: only at the start of a block.
                if list != 0 {
                    return Err(bad("hpack: table size update after a field"));
                }
                let n = integer(b, &mut at, 5)?;
                if n > self.max {
                    return Err(bad("hpack: table size update above the advertised limit"));
                }
                self.limit = n;
                self.evict();
                continue;
            } else {
                let (prefix, index) = if x & 0xc0 == 0x40 {
                    (6, true)
                } else {
                    (4, false)
                };
                let i = integer(b, &mut at, prefix)?;
                let name = if i == 0 {
                    Name::parse(self.string(b, &mut at)?)
                } else {
                    self.entry(i)?.0
                };
                let value = self.string(b, &mut at)?;
                if index {
                    self.insert(name.clone(), value.clone());
                }
                (name, value)
            };
            list += name.len() + value.len() + ENTRY_OVERHEAD;
            if malformed.is_none() {
                malformed = if list > max_list {
                    Some("hpack: header list too large")
                } else {
                    out.add(name, &value).err()
                };
            }
        }
        Ok(malformed.map_or(Ok(out), |what| Err(bad(what))))
    }
}

/// Appends a request header block: pseudo-headers, then `headers` as literals without
/// indexing (`never indexed` for credentials), with the static-table entry wherever a field
/// has one. As on HTTP/1.1 the body's `content-length` replaces the caller's: `body` is its
/// length (`None`: unknown, none sent), `Some(0)` is sent only for the methods with payload
/// semantics.
pub(crate) fn encode_request(
    out: &mut Vec<u8>,
    method: Method,
    [scheme, authority, path]: [&str; 3],
    headers: &Headers,
    body: Option<u64>,
) {
    match method {
        Method::Get => out.push(0x82),
        Method::Post => out.push(0x83),
        m => field(out, 0, ":method", m.as_str().as_bytes()),
    }
    out.push(if scheme == "https" { 0x87 } else { 0x86 });
    if path == "/" {
        out.push(0x84);
    } else {
        field(out, 0, ":path", path.as_bytes());
    }
    field(out, 0, ":authority", authority.as_bytes());
    for (name, value, marked) in headers.fields() {
        if connection_specific(name)
            || matches!(name, "host" | "content-length")
            // HTTP/2 allows only `te: trailers` (RFC 9113 §8.2.2).
            || (name == "te" && value != "trailers")
        {
            continue;
        }
        let sensitive = marked || CREDENTIALS.contains(&name);
        match STATIC.iter().position(|e| *e == (name, value)) {
            Some(i) if !sensitive => encode_integer(out, 0x80, 7, i + 1),
            _ => field(
                out,
                if sensitive { NEVER_INDEXED } else { 0 },
                name,
                value.as_bytes(),
            ),
        }
    }
    match body {
        Some(0) if !matches!(method, Method::Post | Method::Put | Method::Patch) => {}
        Some(n) => field(out, 0, "content-length", n.to_string().as_bytes()),
        None => {}
    }
}

/// The literal's flag for a field no intermediary may index (RFC 7541 §6.2.3).
const NEVER_INDEXED: u8 = 0x10;

/// A literal field with `flags` ([`NEVER_INDEXED`] or none), its name from the static table if
/// it has one there. Neither side is Huffman coded.
fn field(out: &mut Vec<u8>, flags: u8, name: &str, value: &[u8]) {
    if let Some(i) = STATIC.iter().position(|e| e.0 == name) {
        encode_integer(out, flags, 4, i + 1);
    } else {
        encode_integer(out, flags, 4, 0);
        encode_integer(out, 0, 7, name.len());
        out.extend_from_slice(name.as_bytes());
    }
    encode_integer(out, 0, 7, value.len());
    out.extend_from_slice(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn huffman_rfc_vectors() {
        for (enc, dec) in [
            ("f1e3 c2e5 f23a 6ba0 ab90 f4ff", "www.example.com"),
            ("a8eb 1064 9cbf", "no-cache"),
            ("25a8 49e9 5ba9 7d7f", "custom-key"),
            ("25a8 49e9 5bb8 e8b4 bf", "custom-value"),
            ("6402", "302"),
            ("aec3 771a 4b", "private"),
            (
                "d07a be94 1054 d444 a820 0595 040b 8166 e082 a62d 1bff",
                "Mon, 21 Oct 2013 20:13:21 GMT",
            ),
            (
                "9d29 ad17 1863 c78f 0b97 c8e9 ae82 ae43 d3",
                "https://www.example.com",
            ),
        ] {
            let mut out = Vec::new();
            huffman_decode(&hex(enc), &mut out).expect(dec);
            assert_eq!(out, dec.as_bytes());
        }
        let mut out = Vec::new();
        assert!(
            huffman_decode(&[0xff, 0xff, 0xff, 0xff], &mut out).is_err(),
            "EOS"
        );
        assert!(
            huffman_decode(&hex("f1e3 c2e5 f23a 6ba0 ab90 f4fe"), &mut out).is_err(),
            "padding"
        );
    }

    /// RFC 7541 C.6: responses with Huffman coding, 256-byte table, eviction.
    #[test]
    fn rfc_c6_response_sequence() {
        let mut d = Decoder::new(256);
        let b1 = d
            .decode(
                &hex("4882 6402 5885 aec3 771a 4b61 96d0 7abe 9410 54d4 44a8 2005 9504 0b81 66e0 82a6 2d1b ff6e 919d 29ad 1718 63c7 8f0b 97c8 e9ae 82ae 43d3"),
                1 << 16,
            )
            .expect("first")
            .expect("well-formed");
        assert_eq!(b1.status, Some(302));
        assert_eq!(b1.headers.get("location"), Some("https://www.example.com"));
        assert_eq!(d.size, 222);
        let b2 = d
            .decode(&hex("4883 640e ffc1 c0bf"), 1 << 16)
            .expect("second")
            .expect("well-formed");
        assert_eq!(b2.status, Some(307));
        assert_eq!(b2.headers.get("cache-control"), Some("private"));
        assert_eq!(d.size, 222);
        let b3 = d
            .decode(
                &hex("88c1 6196 d07a be94 1054 d444 a820 0595 040b 8166 e084 a62d 1bff c05a 839b d9ab 77ad 94e7 821d d7f2 e6c7 b335 dfdf cd5b 3960 d5af 2708 7f36 72c1 ab27 0fb5 291f 9587 3160 65c0 03ed 4ee5 b106 3d50 07"),
                1 << 16,
            )
            .expect("third")
            .expect("well-formed");
        assert_eq!(b3.status, Some(200));
        assert_eq!(b3.headers.get("content-encoding"), Some("gzip"));
        assert_eq!(
            b3.headers.get("set-cookie"),
            Some("foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1")
        );
        assert_eq!(d.size, 215);
    }

    #[test]
    fn rejects_undecodable_blocks() {
        let mut d = Decoder::new(4096);
        for bad in [
            &[0x80][..],                           // index 0
            &[0xbf, 0x80],                         // truncated integer / out of range
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff], // overflow
            &[0x3f, 0xe2, 0x1f],                   // size update above limit
            &[0x88, 0x20],                         // size update after a field
            &[0x40, 0x0a],                         // truncated string
        ] {
            assert!(d.decode(bad, 1 << 16).is_err(), "{bad:?}");
        }
    }

    /// A malformed header list is a stream error: the block still decodes to its end, so the
    /// dynamic table stays in sync with the encoder.
    #[test]
    fn malformed_lists_keep_the_table_in_sync() {
        let mut d = Decoder::new(4096);
        for bad in [
            &[0x84][..],                           // :path in a response
            &[0x88, 0x88],                         // duplicate :status
            &[0x48, 0x02, b'2', b'0'],             // :status not 3 digits
            &[0x48, 0x03, b'+', b'2', b'0'],       // :status not digits
            &[0x00, 0x01, b'A', 0x00],             // uppercase name
            &[0x79, 0x01, b'x'],                   // transfer-encoding (static 57)
            &[0x00, 0x02, b't', b'e', 0x01, b'x'], // te other than trailers
            &[0x88, 0x00, 0x01, b'x', 0x01, 0x7f], // control byte in a value
            &[0x88, 0x00, 0x01, b'x', 0x01, 0xff], // not UTF-8
        ] {
            assert!(d.decode(bad, 1 << 16).is_ok_and(|b| b.is_err()), "{bad:?}");
        }
        assert!(
            d.decode(&[0x88], 10).is_ok_and(|b| b.is_err()),
            "list limit"
        );
        // Indexed entries after the error are still added: `x: y`, then a bad value `z: \x7f`.
        let first = [
            0x88, 0x88, 0x40, 0x01, b'x', 0x01, b'y', 0x40, 0x01, b'z', 0x01, 0x7f,
        ];
        let before = d.table.len();
        assert!(d.decode(&first, 1 << 16).is_ok_and(|b| b.is_err()));
        assert_eq!(d.table.len(), before + 2);
        let b = d.decode(&[0x88, 0xbf], 1 << 16).expect("decodes");
        assert_eq!(b.expect("well-formed").headers.get("x"), Some("y"));
        assert!(
            d.decode(&[0x88, 0xbe], 1 << 16).is_ok_and(|b| b.is_err()),
            "the bad value still occupies its entry"
        );
    }

    #[test]
    fn encodes_requests() {
        let mut h = Headers::new();
        h.insert("user-agent", "t").unwrap();
        h.insert("connection", "close").unwrap();
        h.insert_sensitive("authorization", "x").unwrap();
        h.insert("content-length", "999").unwrap();
        h.insert("te", "gzip").unwrap();
        h.insert("accept-encoding", "gzip, deflate").unwrap();
        let mut out = Vec::new();
        encode_request(&mut out, Method::Get, ["https", "a.b", "/p"], &h, None);
        assert_eq!(&out[..3], &[0x82, 0x87, 0x04]);
        assert_eq!(out.last(), Some(&0x90), "accept-encoding indexed");
        assert_eq!(STATIC[15], ("accept-encoding", "gzip, deflate"));
        assert!(!out.windows(10).any(|w| w == b"connection"));
        assert!(!out.windows(2).any(|w| w == b"te"), "te: gzip dropped");
        assert!(
            out.windows(2).any(|w| w == [0x1f, 8]),
            "authorization never indexed"
        );

        let mut d = Decoder::new(4096);
        let mut block = vec![0x88]; // :status 200, so the block decodes as a response
        let mut post = Vec::new();
        encode_request(&mut post, Method::Post, ["https", "a", "/"], &h, Some(3));
        block.extend_from_slice(&post[6..]); // past :method :scheme :path, :authority "a"
        let got = d
            .decode(&block, 1 << 16)
            .expect("decodes")
            .expect("well-formed");
        assert_eq!(
            got.headers.get_all("content-length").collect::<Vec<_>>(),
            ["3"],
            "caller content-length replaced"
        );
        assert_eq!(got.headers.get("authorization"), Some("x"));

        let mut get = Vec::new();
        encode_request(
            &mut get,
            Method::Get,
            ["http", "a", "/"],
            &Headers::new(),
            Some(0),
        );
        assert_eq!(
            get,
            [0x82, 0x86, 0x84, 0x01, 0x01, b'a'],
            "no length for a GET"
        );
        let mut v = Vec::new();
        encode_integer(&mut v, 0, 5, 1337);
        assert_eq!(v, [31, 154, 10]);
        let mut at = 0;
        assert_eq!(integer(&v, &mut at, 5).expect("int"), 1337);
    }

    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0xdead_beef_cafe_f00du64;
        let mut d = Decoder::new(256);
        for _ in 0..30_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = (seed % 24) as usize;
            let b: Vec<u8> = (0..len)
                .map(|i| (seed >> (i % 8 * 8)) as u8 ^ i as u8)
                .collect();
            let _ = d.decode(&b, 1 << 12);
            let mut out = Vec::new();
            let _ = huffman_decode(&b, &mut out);
        }
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Prefix integers never panic or read past their input.
    #[kani::proof]
    #[kani::unwind(8)]
    fn integer_total() {
        let b: [u8; 6] = kani::any();
        let n: u32 = kani::any();
        kani::assume(n >= 1 && n <= 8);
        let mut at = 0;
        if integer(&b, &mut at, n).is_ok() {
            assert!(at <= b.len());
        }
    }

    /// Huffman decoding of any 3 bytes: no panic, output bounded.
    #[kani::proof]
    #[kani::unwind(26)]
    fn huffman_total() {
        let b: [u8; 3] = kani::any();
        let mut out = Vec::new();
        if huffman_decode(&b, &mut out).is_ok() {
            assert!(out.len() <= 4);
        }
    }
}
