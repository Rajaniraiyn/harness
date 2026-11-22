//! HTTP/1.1 client framing (RFC 9112): request encoding, response head
//! parsing (zero-copy header values over the received bytes) and body
//! framing (`Content-Length`, chunked, read-until-close). Pure functions
//! over byte slices: malformed input is an error, never a panic.

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Version, header};

use crate::error::NetError;
use crate::util::{has_token, list, parse_u64};

/// How a stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// The peer's own end: plain TCP's FIN, or TLS's `close_notify`.
    Peer,
    /// A TCP FIN under TLS without `close_notify`: anyone on the path may
    /// have cut the stream there.
    BareFin,
}

/// Largest response head accepted (`WinHTTP`'s default limit is 64 KiB).
pub(crate) const MAX_HEAD: usize = 64 * 1024;
/// Most header fields in one head.
const MAX_HEADERS: usize = 256;
/// Longest chunk-size line (size + extensions).
const MAX_CHUNK_LINE: usize = 4 * 1024;
/// Total trailer section bytes accepted (discarded).
const MAX_TRAILERS: usize = 64 * 1024;

fn bad(what: &str) -> NetError {
    NetError::Protocol(format!("malformed HTTP/1.1 response: {what}"))
}

// ——————————————————————————————— request ———————————————————————————————

/// Append the request head for `method` `target` to `out`. `host` is the
/// `Host` value (used unless `headers` has one); `extra` fields follow the
/// caller's; `body_len` adds `Content-Length` (required for methods with
/// payload semantics). Caller-supplied `Content-Length` /
/// `Transfer-Encoding` are replaced by the actual framing.
pub(crate) fn encode_request<'n, 'v>(
    out: &mut Vec<u8>,
    method: &Method,
    target: &str,
    host: &str,
    headers: &HeaderMap,
    extra: impl IntoIterator<Item = (&'n str, &'v [u8])>,
    body_len: Option<usize>,
) {
    out.extend_from_slice(method.as_str().as_bytes());
    out.push(b' ');
    out.extend_from_slice(if target.is_empty() {
        b"/"
    } else {
        target.as_bytes()
    });
    out.extend_from_slice(b" HTTP/1.1\r\n");
    if !headers.contains_key(header::HOST) {
        out.extend_from_slice(b"Host: ");
        out.extend_from_slice(host.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    for (name, value) in headers {
        if name == header::CONTENT_LENGTH || name == header::TRANSFER_ENCODING {
            continue;
        }
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    for (name, value) in extra {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    if let Some(len) = super::content_length(method, body_len, &mut [0; 20]) {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(len);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

/// `host[:port]` for the `Host` header (default port omitted, IPv6 bracketed).
pub(crate) fn host_header(host: &str, port: u16, default_port: u16) -> String {
    let v6 = host.contains(':');
    let default = port == default_port;
    let mut s = String::with_capacity(host.len() + 8);
    if v6 {
        s.push('[');
    }
    s.push_str(host);
    if v6 {
        s.push(']');
    }
    if !default {
        s.push(':');
        s.push_str(&port.to_string());
    }
    s
}

// ——————————————————————————————— response head ———————————————————————————————

/// Length of the response head at the front of `buf` (through the blank
/// line), `None` if incomplete. Accepts CRLF and bare LF line ends.
/// `scanned`: a prefix an earlier call found no blank line in (see
/// [`rescan_from`]), so a head trickling in is scanned once, not once per
/// read.
///
/// # Errors
/// No complete head within [`MAX_HEAD`] bytes.
pub(crate) fn head_len(buf: &[u8], scanned: usize) -> Result<Option<usize>, NetError> {
    // Also when the whole head came in one read.
    let found = |end| {
        if end > MAX_HEAD {
            Err(bad("head too large"))
        } else {
            Ok(Some(end))
        }
    };
    let from = scanned.min(buf.len());
    for at in memchr::memchr_iter(b'\n', &buf[from..]).map(|i| from + i) {
        // Blank line: "\n\n" or "\n\r\n".
        match buf[at + 1..] {
            [b'\n', ..] => return found(at + 2),
            [b'\r', b'\n', ..] => return found(at + 3),
            _ => {}
        }
    }
    if buf.len() > MAX_HEAD {
        Err(bad("head too large"))
    } else {
        Ok(None)
    }
}

/// Where the next [`head_len`] of `buf`, grown, may start: a blank line
/// spans at most three bytes, so a `\n` in the last two may still begin one.
pub(crate) fn rescan_from(buf: &[u8]) -> usize {
    buf.len().saturating_sub(2)
}

/// A parsed response head.
#[derive(Debug)]
pub(crate) struct ResponseHead {
    pub status: u16,
    pub version: Version,
    pub headers: HeaderMap,
}

/// Trim trailing `\r` of a line.
fn line(l: &[u8]) -> &[u8] {
    l.strip_suffix(b"\r").unwrap_or(l)
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Parse a complete head (`head` = exactly [`head_len`] bytes). Header
/// values are zero-copy slices of `head`.
///
/// # Errors
/// [`NetError::Protocol`] for any syntax violation (obsolete line folding
/// and whitespace before the colon are rejected, RFC 9112 §5).
pub(crate) fn parse_head(head: &Bytes) -> Result<ResponseHead, NetError> {
    let mut lines = head.split(|&b| b == b'\n');
    let status_line = line(lines.next().ok_or_else(|| bad("empty"))?);
    // "HTTP/1.x SP 3DIGIT [SP reason]"
    let (version, rest) = match status_line {
        [
            b'H',
            b'T',
            b'T',
            b'P',
            b'/',
            b'1',
            b'.',
            minor,
            b' ',
            rest @ ..,
        ] => {
            let v = match minor {
                b'1' => Version::HTTP_11,
                b'0' => Version::HTTP_10,
                _ => return Err(bad("version")),
            };
            (v, rest)
        }
        _ => return Err(bad("status line")),
    };
    let status = match rest {
        [a, b, c, tail @ ..]
            if a.is_ascii_digit()
                && b.is_ascii_digit()
                && c.is_ascii_digit()
                && (tail.is_empty() || tail[0] == b' ') =>
        {
            u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0')
        }
        _ => return Err(bad("status code")),
    };
    if !(100..=999).contains(&status) {
        return Err(bad("status code"));
    }
    let base = head.as_ptr() as usize;
    let mut headers = HeaderMap::new();
    for raw in lines {
        let l = line(raw);
        if l.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(bad("too many header fields"));
        }
        if l[0] == b' ' || l[0] == b'\t' {
            return Err(bad("obsolete line folding"));
        }
        let colon = memchr::memchr(b':', l).ok_or_else(|| bad("header without colon"))?;
        let name = &l[..colon];
        if name.is_empty() || !name.iter().copied().all(is_tchar) {
            return Err(bad("header name"));
        }
        let v = trim(&l[colon + 1..]);
        let name = HeaderName::from_bytes(name).map_err(|_| bad("header name"))?;
        let start = v.as_ptr() as usize - base;
        let value = HeaderValue::from_maybe_shared(head.slice(start..start + v.len()))
            .map_err(|_| bad("header value"))?;
        headers.append(name, value);
    }
    Ok(ResponseHead {
        status,
        version,
        headers,
    })
}

// ——————————————————————————————— body framing ———————————————————————————————

/// How the response body is delimited (RFC 9112 §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framing {
    /// No body (HEAD, 1xx, 204, 304, or `Content-Length: 0`).
    Empty,
    Length(u64),
    Chunked,
    /// Until the server closes the connection (never reusable).
    Close,
}

/// Body framing for a response to `method`.
///
/// # Errors
/// Invalid or conflicting `Content-Length`, or chunked not last.
pub(crate) fn framing(
    method: &Method,
    status: u16,
    headers: &HeaderMap,
) -> Result<Framing, NetError> {
    if *method == Method::HEAD || crate::util::bodyless(status) {
        return Ok(Framing::Empty);
    }
    if let Some(te) = last_token(headers, &header::TRANSFER_ENCODING) {
        return Ok(if te.eq_ignore_ascii_case(b"chunked") {
            Framing::Chunked
        } else {
            Framing::Close
        });
    }
    Ok(match content_length(headers)? {
        Some(0) => Framing::Empty,
        Some(n) => Framing::Length(n),
        None => Framing::Close,
    })
}

/// The body length a final h2 / h3 response head announces, which DATA
/// must match: `prior` when the request fixed it (`Some(0)` for `HEAD`),
/// none for a 1xx / 204 / 304, else its `Content-Length` (`None`: until
/// the stream ends).
///
/// # Errors
/// Invalid or conflicting `Content-Length`.
pub(crate) fn announced_len(
    prior: Option<u64>,
    status: u16,
    headers: &HeaderMap,
) -> Result<Option<u64>, NetError> {
    if prior.is_some() {
        return Ok(prior);
    }
    if crate::util::bodyless(status) {
        return Ok(Some(0));
    }
    content_length(headers)
}

/// The `Content-Length` of a response (repeated equal values collapse).
///
/// # Errors
/// Invalid or conflicting values.
pub(crate) fn content_length(headers: &HeaderMap) -> Result<Option<u64>, NetError> {
    let mut len: Option<u64> = None;
    // Nested loops, not `list(..).try_fold`: smaller code (no flattening adaptor).
    for v in headers.get_all(header::CONTENT_LENGTH) {
        for part in v.as_bytes().split(|&b| b == b',') {
            let n = parse_u64(trim(part)).ok_or_else(|| bad("content-length"))?;
            if len.is_some_and(|l| l != n) {
                return Err(bad("conflicting content-length"));
            }
            len = Some(n);
        }
    }
    Ok(len)
}

fn trim(mut v: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = v {
        v = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = v {
        v = rest;
    }
    v
}

/// Last comma-separated token of the (combined) field `name`.
fn last_token<'h>(headers: &'h HeaderMap, name: &HeaderName) -> Option<&'h [u8]> {
    list(headers, name).rfind(|t| !t.is_empty())
}

/// The connection may be reused after this response (RFC 9112 §9.3):
/// never after `Transfer-Encoding` with `Content-Length` or in HTTP/1.0,
/// where the framing may be a smuggling attempt (RFC 9112 §6.1).
pub(crate) fn keep_alive(version: Version, headers: &HeaderMap) -> bool {
    let te = headers.contains_key(header::TRANSFER_ENCODING);
    if (te && (version == Version::HTTP_10 || headers.contains_key(header::CONTENT_LENGTH)))
        || has_token(headers, &header::CONNECTION, b"close")
    {
        return false;
    }
    version == Version::HTTP_11 || has_token(headers, &header::CONNECTION, b"keep-alive")
}

/// One step of [`BodyDecoder::step`] over the front of the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// More bytes needed (none consumed).
    Need,
    /// Discard this many framing bytes.
    Skip(usize),
    /// This many bytes are body data.
    Data(usize),
    /// Body complete after discarding this many bytes.
    Done(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chunk {
    Size,
    Data(u64),
    DataEnd,
    Trailers(usize),
}

/// Incremental body decoder; works for any split of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyDecoder {
    Length(u64),
    Chunked(Chunk),
    Close,
    Done,
}

impl BodyDecoder {
    pub(crate) fn new(f: Framing) -> Self {
        match f {
            Framing::Empty => Self::Done,
            Framing::Length(n) => Self::Length(n),
            Framing::Chunked => Self::Chunked(Chunk::Size),
            Framing::Close => Self::Close,
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        *self == Self::Done
    }

    /// End of stream reached: `Ok` if that legitimately ends the body.
    ///
    /// A body delimited by the close is complete only on the peer's own end
    /// ([`End::Peer`], RFC 9112 §9.8): with nothing else to frame it, a
    /// forged FIN would pass a truncated body off as whole.
    ///
    /// # Errors
    /// The body was cut short, or may have been.
    pub(crate) fn eof(&mut self, end: End) -> Result<(), NetError> {
        match self {
            Self::Done => Ok(()),
            Self::Close if end == End::Peer => {
                *self = Self::Done;
                Ok(())
            }
            Self::Close => Err(NetError::Protocol(
                "TLS connection closed without close_notify: the response body may be truncated"
                    .into(),
            )),
            _ => Err(NetError::Protocol(
                "connection closed before the response body was complete".into(),
            )),
        }
    }

    /// Decode from the front of `buf`.
    ///
    /// # Errors
    /// Malformed chunked framing.
    pub(crate) fn step(&mut self, buf: &[u8]) -> Result<Step, NetError> {
        match self {
            Self::Done => Ok(Step::Done(0)),
            Self::Close => Ok(if buf.is_empty() {
                Step::Need
            } else {
                Step::Data(buf.len())
            }),
            Self::Length(rem) => {
                if buf.is_empty() {
                    return Ok(Step::Need);
                }
                let n = (*rem).min(buf.len() as u64);
                *rem -= n;
                if *rem == 0 {
                    *self = Self::Done;
                }
                Ok(Step::Data(n as usize))
            }
            Self::Chunked(c) => {
                let (next, step) = chunk_step(*c, buf)?;
                *self = next.map_or(Self::Done, Self::Chunked);
                Ok(step)
            }
        }
    }
}

/// `(next state | None = done, step)`.
fn chunk_step(c: Chunk, buf: &[u8]) -> Result<(Option<Chunk>, Step), NetError> {
    match c {
        Chunk::Size => {
            let Some(nl) = memchr::memchr(b'\n', buf) else {
                return if buf.len() > MAX_CHUNK_LINE {
                    Err(bad("chunk size line too long"))
                } else {
                    Ok((Some(c), Step::Need))
                };
            };
            if nl > MAX_CHUNK_LINE {
                return Err(bad("chunk size line too long"));
            }
            let l = line(&buf[..nl]);
            let digits = l.iter().take_while(|b| b.is_ascii_hexdigit()).count();
            if digits == 0 || digits > 16 {
                return Err(bad("chunk size"));
            }
            let rest = trim(&l[digits..]);
            if !(rest.is_empty() || rest[0] == b';') {
                return Err(bad("chunk size"));
            }
            let size = l[..digits].iter().fold(0u64, |acc, &b| {
                (acc << 4) | u64::from((b as char).to_digit(16).unwrap_or(0))
            });
            let next = if size == 0 {
                Chunk::Trailers(0)
            } else {
                Chunk::Data(size)
            };
            Ok((Some(next), Step::Skip(nl + 1)))
        }
        Chunk::Data(rem) => {
            if buf.is_empty() {
                return Ok((Some(c), Step::Need));
            }
            let n = rem.min(buf.len() as u64);
            let next = if n == rem {
                Chunk::DataEnd
            } else {
                Chunk::Data(rem - n)
            };
            Ok((Some(next), Step::Data(n as usize)))
        }
        Chunk::DataEnd => match buf {
            [b'\r', b'\n', ..] => Ok((Some(Chunk::Size), Step::Skip(2))),
            [b'\n', ..] => Ok((Some(Chunk::Size), Step::Skip(1))),
            [] | [b'\r'] => Ok((Some(c), Step::Need)),
            _ => Err(bad("missing CRLF after chunk data")),
        },
        Chunk::Trailers(seen) => {
            let Some(nl) = memchr::memchr(b'\n', buf) else {
                return if seen + buf.len() > MAX_TRAILERS {
                    Err(bad("trailers too large"))
                } else {
                    Ok((Some(c), Step::Need))
                };
            };
            if line(&buf[..nl]).is_empty() {
                return Ok((None, Step::Done(nl + 1)));
            }
            let seen = seen + nl + 1;
            if seen > MAX_TRAILERS {
                return Err(bad("trailers too large"));
            }
            Ok((Some(Chunk::Trailers(seen)), Step::Skip(nl + 1)))
        }
    }
}

/// Decode a whole body from `input` split at arbitrary points (`split`
/// yields chunk sizes): the reference loop the transfer driver follows.
#[cfg(any(test, kani))]
fn decode_all(
    framing: Framing,
    input: &[u8],
    mut split: impl FnMut() -> usize,
) -> Result<(Vec<u8>, usize), NetError> {
    let mut dec = BodyDecoder::new(framing);
    let mut buf: Vec<u8> = Vec::new();
    let mut fed = 0;
    let mut out = Vec::new();
    loop {
        match dec.step(&buf)? {
            Step::Need => {
                if fed == input.len() {
                    dec.eof(End::Peer)?;
                    return Ok((out, buf.len()));
                }
                let n = split().clamp(1, input.len() - fed);
                buf.extend_from_slice(&input[fed..fed + n]);
                fed += n;
            }
            Step::Skip(n) => {
                buf.drain(..n);
            }
            Step::Data(n) => {
                out.extend(buf.drain(..n));
            }
            Step::Done(n) => {
                buf.drain(..n);
                return Ok((out, input.len() - fed + buf.len()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(s: &str) -> Result<ResponseHead, NetError> {
        let b = Bytes::copy_from_slice(s.as_bytes());
        let n = head_len(&b, 0)?.expect("complete");
        parse_head(&b.slice(..n))
    }

    #[test]
    fn parses_heads() {
        let h = head("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A:  b c \r\nx-a: d\r\n\r\nhello")
            .expect("head");
        assert_eq!(h.status, 200);
        assert_eq!(h.version, Version::HTTP_11);
        let all: Vec<_> = h.headers.get_all("x-a").iter().collect();
        assert_eq!(all, ["b c", "d"]);
        let h = head("HTTP/1.0 204\n\n").expect("bare LF, no reason");
        assert_eq!((h.status, h.version), (204, Version::HTTP_10));
        for bad in [
            "HTTP/2 200 OK\r\n\r\n",
            "HTTP/1.1 20 OK\r\n\r\n",
            "HTTP/1.1 200OK\r\n\r\n",
            "HTTP/1.1 099 x\r\n\r\n",
            "HTTP/1.1 200 OK\r\n folded\r\n\r\n",
            "HTTP/1.1 200 OK\r\nname : v\r\n\r\n",
            "HTTP/1.1 200 OK\r\nno-colon\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\x01b\r\n\r\n",
            "HTTP/1.1 200 OK\r\n: v\r\n\r\n",
        ] {
            assert!(head(bad).is_err(), "{bad:?}");
        }
        assert_eq!(head_len(b"HTTP/1.1 200 OK\r\nA: b\r\n", 0).expect("ok"), None);
        assert_eq!(head_len(b"HTTP/1.1 200 OK\r\n\r", 0).expect("ok"), None);
        assert!(head_len(&vec![b'a'; MAX_HEAD + 1], 0).is_err());
        let mut whole = b"HTTP/1.1 200 OK\r\nx: ".to_vec();
        whole.resize(MAX_HEAD, b'a');
        whole.extend_from_slice(b"\r\n\r\n");
        assert!(head_len(&whole, 0).is_err(), "too large, though complete");
        whole.drain(20..30);
        assert_eq!(head_len(&whole, 0).expect("fits"), Some(MAX_HEAD - 6));
        // Fed a byte at a time, scanning only what is new: the same answer.
        for text in [
            "HTTP/1.1 200 OK\r\nA: b\r\n\r\nbody",
            "HTTP/1.0 204\n\nx",
            "HTTP/1.1 200 OK\n\r\n",
        ] {
            let whole = head_len(text.as_bytes(), 0).expect("ok");
            let mut scanned = 0;
            let mut found = None;
            for end in 1..=text.len() {
                let part = &text.as_bytes()[..end];
                if let Some(n) = head_len(part, scanned).expect("ok") {
                    found = Some(n);
                    break;
                }
                scanned = rescan_from(part);
            }
            assert_eq!(found, whole, "{text:?}");
        }
    }

    #[test]
    fn framing_rules() {
        let h = |pairs: &[(&str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.append(
                    HeaderName::from_bytes(k.as_bytes()).expect("name"),
                    HeaderValue::from_str(v).expect("value"),
                );
            }
            m
        };
        let get = Method::GET;
        assert_eq!(
            framing(&get, 200, &h(&[("content-length", "10")])).ok(),
            Some(Framing::Length(10))
        );
        assert_eq!(
            framing(&get, 200, &h(&[("content-length", "10, 10")])).ok(),
            Some(Framing::Length(10))
        );
        assert!(
            framing(
                &get,
                200,
                &h(&[("content-length", "10"), ("content-length", "11")])
            )
            .is_err()
        );
        assert!(framing(&get, 200, &h(&[("content-length", "-1")])).is_err());
        assert!(framing(&get, 200, &h(&[("content-length", "99999999999999999999")])).is_err());
        assert_eq!(
            framing(
                &get,
                200,
                &h(&[
                    ("transfer-encoding", "gzip, chunked"),
                    ("content-length", "3")
                ])
            )
            .ok(),
            Some(Framing::Chunked)
        );
        assert_eq!(
            framing(&get, 200, &h(&[("transfer-encoding", "chunked, gzip")])).ok(),
            Some(Framing::Close)
        );
        assert_eq!(
            framing(&Method::HEAD, 200, &h(&[("content-length", "10")])).ok(),
            Some(Framing::Empty)
        );
        assert_eq!(framing(&get, 304, &h(&[])).ok(), Some(Framing::Empty));
        assert_eq!(framing(&get, 200, &h(&[])).ok(), Some(Framing::Close));
        // h2 / h3: what DATA must add up to.
        let cl = h(&[("content-length", "10")]);
        assert_eq!(announced_len(None, 200, &cl).ok(), Some(Some(10)));
        assert_eq!(announced_len(Some(0), 200, &cl).ok(), Some(Some(0)), "HEAD");
        assert_eq!(announced_len(None, 304, &cl).ok(), Some(Some(0)));
        assert_eq!(announced_len(None, 204, &h(&[])).ok(), Some(Some(0)));
        assert_eq!(announced_len(None, 200, &h(&[])).ok(), Some(None));
        assert!(announced_len(None, 200, &h(&[("content-length", "x")])).is_err());
        assert!(keep_alive(Version::HTTP_11, &h(&[])));
        assert!(!keep_alive(
            Version::HTTP_11,
            &h(&[("connection", "Keep-Alive, close")])
        ));
        assert!(!keep_alive(Version::HTTP_10, &h(&[])));
        assert!(
            !keep_alive(
                Version::HTTP_11,
                &h(&[("transfer-encoding", "chunked"), ("content-length", "3")])
            ),
            "both framings: not reused"
        );
        assert!(keep_alive(
            Version::HTTP_11,
            &h(&[("transfer-encoding", "chunked")])
        ));
        assert!(
            !keep_alive(
                Version::HTTP_10,
                &h(&[
                    ("transfer-encoding", "chunked"),
                    ("connection", "keep-alive")
                ])
            ),
            "transfer-encoding in HTTP/1.0: not reused"
        );
        assert!(keep_alive(
            Version::HTTP_10,
            &h(&[("connection", "keep-alive")])
        ));
    }

    /// Every split point of every input decodes identically.
    #[test]
    fn chunked_any_split() {
        let wire = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nTrailer: x\r\n\r\nNEXT";
        for step in 1..=wire.len() {
            let (body, left) = decode_all(Framing::Chunked, wire, || step).expect("decode");
            assert_eq!(body, b"hello world", "split {step}");
            assert_eq!(left, 4, "pipelined bytes left, split {step}");
        }
        let (body, _) = decode_all(Framing::Length(3), b"abcdef", || 1).expect("length");
        assert_eq!(body, b"abc");
        let (body, _) = decode_all(Framing::Close, b"abcdef", || 2).expect("close");
        assert_eq!(body, b"abcdef");
        assert!(
            decode_all(Framing::Length(10), b"abc", || 1).is_err(),
            "truncated"
        );
        assert!(
            decode_all(Framing::Chunked, b"5\r\nhel", || 1).is_err(),
            "truncated"
        );
        for bad in [
            &b"x\r\n"[..],
            b"5\r\nhelloXX",
            b"12345678901234567\r\n",
            b"5 x\r\n",
        ] {
            assert!(decode_all(Framing::Chunked, bad, || 1).is_err(), "{bad:?}");
        }
    }

    /// A close-delimited body ends cleanly only on an authenticated end
    /// (plain TCP, TLS `close_notify`); a bare FIN under TLS fails it, after
    /// the bytes that came. Length / chunked framing is unaffected.
    #[test]
    fn close_delimited_body_needs_an_authenticated_end() {
        let mut dec = BodyDecoder::new(Framing::Close);
        assert!(matches!(dec.step(b"ab"), Ok(Step::Data(2))));
        assert!(dec.eof(End::BareFin).is_err(), "bare FIN under TLS");
        let mut dec = BodyDecoder::new(Framing::Close);
        assert!(dec.eof(End::Peer).is_ok(), "close_notify or plain TCP");
        let mut dec = BodyDecoder::new(Framing::Length(2));
        assert!(matches!(dec.step(b"ab"), Ok(Step::Data(2))));
        assert!(matches!(dec.step(b""), Ok(Step::Done(0))));
        assert!(dec.eof(End::BareFin).is_ok(), "complete by its length");
    }

    /// Pseudo-random garbage and random splits never panic.
    #[test]
    fn fuzz_never_panics() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet = b"0123456789abcdefABCDEF\r\n;: \tHTP/1.x-";
        for _ in 0..20_000 {
            let len = (rnd() % 64) as usize;
            let input: Vec<u8> = (0..len)
                .map(|_| alphabet[(rnd() % alphabet.len() as u64) as usize])
                .collect();
            let _ = decode_all(Framing::Chunked, &input, || (rnd() % 7) as usize);
            let b = Bytes::from(input);
            if let Ok(Some(n)) = head_len(&b, 0) {
                let _ = parse_head(&b.slice(..n));
            }
        }
    }

    #[test]
    fn encodes_requests() {
        let mut out = Vec::new();
        let mut h = HeaderMap::new();
        h.insert("user-agent", HeaderValue::from_static("t/1"));
        h.insert("content-length", HeaderValue::from_static("999"));
        encode_request(
            &mut out,
            &Method::POST,
            "/p?q",
            "h:8080",
            &h,
            [("Accept-Encoding", &b"gzip, deflate"[..])],
            Some(3),
        );
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "POST /p?q HTTP/1.1\r\nHost: h:8080\r\nuser-agent: t/1\r\nAccept-Encoding: gzip, deflate\r\nContent-Length: 3\r\n\r\n"
        );
        let mut out = Vec::new();
        encode_request(&mut out, &Method::GET, "", "h", &HeaderMap::new(), [], None);
        assert_eq!(out, b"GET / HTTP/1.1\r\nHost: h\r\n\r\n");
        assert_eq!(host_header("::1", 443, 443), "[::1]");
        assert_eq!(host_header("a", 8443, 443), "a:8443");
        assert_eq!(host_header("a", 80, 80), "a");
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Any 6-byte input, any split: the chunked decoder never panics and
    /// never emits more data than it was given.
    #[kani::proof]
    #[kani::unwind(16)]
    fn chunked_decoder_total() {
        let input: [u8; 6] = kani::any();
        let k: usize = kani::any();
        kani::assume(k >= 1 && k <= 6);
        if let Ok((out, _)) = decode_all(Framing::Chunked, &input, || k) {
            assert!(out.len() <= input.len());
        }
    }

    /// `head_len` never reports a length beyond its input.
    #[kani::proof]
    #[kani::unwind(10)]
    fn head_len_in_bounds() {
        let input: [u8; 8] = kani::any();
        if let Ok(Some(n)) = head_len(&input, 0) {
            assert!(n <= input.len());
        }
    }

    /// The decimal parser never overflows (≤ 19 digits).
    #[kani::proof]
    #[kani::unwind(21)]
    fn decimal_no_overflow() {
        let input: [u8; 19] = kani::any();
        let _ = parse_u64(&input);
    }
}
