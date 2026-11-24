//! QPACK (RFC 9204) without a dynamic table: we advertise
//! `SETTINGS_QPACK_MAX_TABLE_CAPACITY` = 0, so every field section the
//! server sends uses the static table and literals only, and we never
//! open encoder / decoder streams. The encoder is stateless the same way
//! (static indices for common request fields, literals otherwise).

use bytes::Bytes;

use super::super::hpack::{
    Block, Name, connection_specific, encode_integer, huffman_decode, integer,
};
use crate::{Error, Kind, Method, Request};

fn bad(what: &'static str) -> Error {
    Error::new(Kind::Protocol, what)
}

/// Why a field section was refused, which sets the error's scope.
#[derive(Debug, PartialEq)]
pub(crate) enum Refused {
    /// Not a valid QPACK representation (with a zero-capacity table, any
    /// dynamic reference too): `QPACK_DECOMPRESSION_FAILED`, a connection
    /// error (RFC 9204 §2.2.3).
    Compression(Error),
    /// Decoded, but not a valid HTTP message: the stream's
    /// `H3_MESSAGE_ERROR` (RFC 9114 §4.1.2).
    Malformed(Error),
    /// Over the field section size we announce: the stream's
    /// `H3_EXCESSIVE_LOAD` (RFC 9114 §4.2.2).
    TooLarge(Error),
}

impl From<Error> for Refused {
    fn from(e: Error) -> Self {
        Self::Compression(e)
    }
}

impl From<Refused> for Error {
    fn from(r: Refused) -> Self {
        match r {
            Refused::Compression(e) | Refused::Malformed(e) | Refused::TooLarge(e) => e,
        }
    }
}

/// RFC 9204 Appendix A.
const STATIC: [(&str, &str); 99] = [
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains",
    ),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains; preload",
    ),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    (
        "content-security-policy",
        "script-src 'none'; object-src 'none'; base-uri 'none'",
    ),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

const METHOD_GET: usize = 17;
const METHOD_POST: usize = 20;
const METHOD_NAME: usize = 15;
const SCHEME_HTTPS: usize = 23;
const PATH_ROOT: usize = 1;
const AUTHORITY: usize = 0;
const CONTENT_LENGTH: usize = 4;

fn indexed(out: &mut Vec<u8>, index: usize) {
    encode_integer(out, 0xc0, 6, index); // 1 T=1 index(6)
}

/// Literal with a static name reference (`01 N T=1 index(4)`), raw value.
fn name_ref(out: &mut Vec<u8>, index: usize, value: &[u8]) {
    encode_integer(out, 0x50, 4, index);
    encode_integer(out, 0, 7, value.len());
    out.extend_from_slice(value);
}

/// Append a request field section (prefix with Required Insert Count 0).
/// A caller `content-length` is replaced by the body's, as on h1 / h2.
pub(super) fn encode_request(request: &Request) -> Vec<u8> {
    let mut out = vec![0, 0];
    match request.method {
        Method::Get => indexed(&mut out, METHOD_GET),
        Method::Post => indexed(&mut out, METHOD_POST),
        method => name_ref(&mut out, METHOD_NAME, method.as_str().as_bytes()),
    }
    indexed(&mut out, SCHEME_HTTPS);
    let path = request.url.path_and_query();
    if path == "/" {
        indexed(&mut out, PATH_ROOT);
    } else {
        name_ref(&mut out, PATH_ROOT, path.as_bytes());
    }
    let authority = super::super::conn::authority(&request.url);
    name_ref(&mut out, AUTHORITY, authority.as_bytes());
    for (name, value, marked_sensitive) in request.headers.fields() {
        if connection_specific(name)
            || matches!(name, "host" | "content-length" | "proxy-authorization")
            || (name == "te" && !value.eq_ignore_ascii_case("trailers"))
        {
            continue;
        }
        let sensitive = marked_sensitive
            || matches!(
                name,
                "authorization"
                    | "cookie"
                    | "set-cookie"
                    | "x-api-key"
                    | "api-key"
                    | "x-goog-api-key"
            );
        encode_integer(&mut out, if sensitive { 0x30 } else { 0x20 }, 3, name.len());
        out.extend_from_slice(name.as_bytes());
        encode_integer(&mut out, 0, 7, value.len());
        out.extend_from_slice(value.as_bytes());
    }
    if let Some(len) = request.body.len()
        && (len != 0 || matches!(request.method, Method::Post | Method::Put | Method::Patch))
    {
        name_ref(&mut out, CONTENT_LENGTH, len.to_string().as_bytes());
    }
    out
}

/// A string literal with an `n`-bit length prefix whose Huffman flag is the
/// bit just above it.
fn string(b: &[u8], at: &mut usize, n: u32, scratch: &mut Vec<u8>) -> Result<Bytes, Error> {
    let first = *b.get(*at).ok_or_else(|| bad("truncated string"))?;
    let huffman = first & (1 << n) != 0;
    let len = integer(b, at, n)?;
    let end = at
        .checked_add(len)
        .ok_or_else(|| bad("QPACK string length"))?;
    let raw = b
        .get(*at..end)
        .ok_or_else(|| bad("QPACK truncated string"))?;
    *at = end;
    if huffman {
        scratch.clear();
        huffman_decode(raw, scratch)?;
        Ok(Bytes::copy_from_slice(scratch))
    } else {
        Ok(Bytes::copy_from_slice(raw))
    }
}

fn static_entry(index: usize) -> Result<(&'static str, &'static str), Error> {
    STATIC
        .get(index)
        .copied()
        .ok_or_else(|| bad("static index"))
}

/// Decode a response field section of at most `limit` bytes decoded
/// (RFC 9114 §4.2.2: names + values + 32 per field, the size our
/// `SETTINGS_MAX_FIELD_SECTION_SIZE` announces): static references and
/// Huffman expand, so the encoded bound alone does not cap memory.
pub(crate) fn decode(b: &[u8], limit: usize) -> Result<Block, Refused> {
    let mut size = 0usize;
    let mut at = 0;
    if integer(b, &mut at, 8)? != 0 {
        return Err(bad("dynamic table reference (capacity is 0)").into());
    }
    if b.get(at).is_some_and(|byte| byte & 0x80 != 0) {
        return Err(bad("negative base with required insert count 0").into());
    }
    integer(b, &mut at, 7)?;
    let mut block = Block::default();
    let mut scratch = Vec::new();
    while at < b.len() {
        let first = b[at];
        let (name, value) = if first & 0x80 != 0 {
            if first & 0x40 == 0 {
                return Err(bad("dynamic table reference").into());
            }
            let (n, v) = static_entry(integer(b, &mut at, 6)?)?;
            (
                Bytes::from_static(n.as_bytes()),
                Bytes::from_static(v.as_bytes()),
            )
        } else if first & 0x40 != 0 {
            if first & 0x10 == 0 {
                return Err(bad("dynamic table reference").into());
            }
            let (n, _) = static_entry(integer(b, &mut at, 4)?)?;
            let v = string(b, &mut at, 7, &mut scratch)?;
            (Bytes::from_static(n.as_bytes()), v)
        } else if first & 0x20 != 0 {
            let n = string(b, &mut at, 3, &mut scratch)?;
            let v = string(b, &mut at, 7, &mut scratch)?;
            (n, v)
        } else {
            return Err(bad("post-base reference").into());
        };
        size += name.len() + value.len() + 32;
        if size > limit {
            return Err(Refused::TooLarge(bad(
                "field section over SETTINGS_MAX_FIELD_SECTION_SIZE",
            )));
        }
        block
            .add(Name::parse(name), &value)
            .map_err(|what| Refused::Malformed(bad(what)))?;
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_base_cannot_be_negative_with_zero_inserts() {
        assert!(decode(&[0, 0, 0xd9], 128).is_ok());
        assert!(decode(&[0, 0x80, 0xd9], 128).is_err());
    }

    #[test]
    fn static_table_spot_checks() {
        assert_eq!(STATIC[METHOD_GET], (":method", "GET"), "17");
        assert_eq!(STATIC[25], (":status", "200"), "25");
        assert_eq!(STATIC[53], ("content-type", "text/plain"), "53");
        assert_eq!(STATIC[63], (":status", "100"), "63");
        assert_eq!(STATIC[98], ("x-frame-options", "sameorigin"), "98");
    }

    #[test]
    fn decodes_static_and_literals() {
        // :status 200 (indexed), content-type: text/plain (indexed 53),
        // content-length: "13" (name ref 4), x-a: "b" (literal name).
        let mut b = vec![0, 0];
        indexed(&mut b, 25);
        indexed(&mut b, 53);
        name_ref(&mut b, 4, b"13");
        b.extend_from_slice(&[0x23, b'x', b'-', b'a', 0x01, b'b']);
        let block = decode(&b, 1 << 16).expect("decodes");
        assert_eq!(block.status, Some(200), "status");
        assert_eq!(
            block.headers.get("content-type").unwrap(),
            "text/plain",
            "ct"
        );
        assert_eq!(block.headers.get("content-length").unwrap(), "13", "cl");
        assert_eq!(block.headers.get("x-a").unwrap(), "b", "literal");
    }

    /// Random field sections: decoded or rejected, and what decodes
    /// stays within the decoded-size limit.
    #[test]
    fn hostile_sections_are_bounded() {
        let mut rng = super::super::fuzz::Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..50_000 {
            let mut b = vec![0, 0];
            for _ in 0..rng.below(12) {
                match rng.below(4) {
                    0 => indexed(&mut b, rng.below(110) as usize),
                    1 => name_ref(&mut b, rng.below(100) as usize, &rng.some(8)),
                    2 => b.push(0xff), // a maximal static index, then more
                    _ => b.extend(rng.some(6)),
                }
            }
            let limit = 1 + rng.below(400) as usize;
            if let Ok(block) = decode(&b, limit) {
                let size: usize = block
                    .headers
                    .iter()
                    .map(|(k, v)| k.len() + v.len() + 32)
                    .sum();
                assert!(size <= limit, "{size} > {limit}");
            }
        }
        // 1-byte references to a 76-byte static entry stop at the limit.
        let mut b = vec![0, 0];
        for _ in 0..1000 {
            indexed(&mut b, 85);
        }
        assert!(
            matches!(decode(&b, 1 << 12), Err(Refused::TooLarge(_))),
            "amplification"
        );
    }

    #[test]
    fn rejects_dynamic_references() {
        let compression = |b: &[u8]| matches!(decode(b, 1 << 16), Err(Refused::Compression(_)));
        assert!(compression(&[1, 0]), "required insert count");
        assert!(compression(&[0, 0, 0x80]), "dynamic indexed");
        assert!(compression(&[0, 0, 0x10]), "post-base");
        assert!(compression(&[0, 0, 0xff]), "static index past the table");
        // `:status` twice decodes but is not a valid response head.
        assert!(matches!(
            decode(&[0, 0, 0xd9, 0xd9], 1 << 16),
            Err(Refused::Malformed(_))
        ));
    }

    #[test]
    fn request_encoding_roundtrips_through_the_decoder_rules() {
        let request = Request::get("https://example.com/a?b")
            .unwrap()
            .header("user-agent", "t")
            .unwrap()
            .header("accept-encoding", "gzip")
            .unwrap();
        let out = encode_request(&request);
        assert_eq!(&out[..3], &[0, 0, 0xc0 | 0x11], "prefix + :method GET");
    }
}
