//! HTTP/1.1 (RFC 9112), sans I/O: bytes in, bytes and values out.
//!
//! The request head is encoded into the caller's buffer; the response head is parsed from the
//! front of the received bytes (64 KiB bound, obsolete line folding and bad bytes rejected);
//! the body is framed by [`framing`] and decoded by [`Decoder`], which works for any split of
//! its input. Malformed input is an [`Error`] of [`Kind::Protocol`], never a panic.

use std::{io::Write as _, ops::Range};

use crate::{Error, Headers, Kind, Method, Status, Url, Version};

/// Largest response head accepted, blank line included.
pub(crate) const MAX_HEAD: usize = 64 * 1024;
/// Most header fields in one head.
const MAX_FIELDS: usize = 256;
/// Longest chunk-size line (size and extensions).
const MAX_CHUNK_LINE: usize = 4 * 1024;
/// Total trailer bytes accepted (and discarded).
const MAX_TRAILERS: usize = 64 * 1024;

const fn bad(ctx: &'static str) -> Error {
    Error::new(Kind::Protocol, ctx)
}

/// The elements of the comma-separated list field `name` over all its lines, trimmed (RFC 9110
/// §5.6.1); empty elements are dropped.
pub(super) fn tokens<'a>(headers: &'a Headers, name: &'a str) -> impl Iterator<Item = &'a str> {
    (headers.get_all(name))
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// Whether the list field `name` has `token` (case-insensitive), e.g. `Connection: close`.
pub(super) fn has_token(headers: &Headers, name: &str, token: &str) -> bool {
    tokens(headers, name).any(|t| t.eq_ignore_ascii_case(token))
}

// ---------------------------------------------------------------- request

/// Appends the request head to `out`: the request line (`proxy_form`: the absolute URL, for a
/// request to an HTTP proxy), `Host` unless `headers` has one, the caller's headers, and the
/// body framing. `body` is the body length: `None` for a chunked body ([`encode_chunk`],
/// [`encode_last_chunk`]), `Some(0)` for none. A caller's `Content-Length` and
/// `Transfer-Encoding` are replaced by the real framing.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the link layer's seam: one flag for the request form"
)]
pub(crate) fn encode_head(
    method: Method,
    url: &Url,
    proxy_form: bool,
    headers: &Headers,
    body: Option<u64>,
    out: &mut Vec<u8>,
) {
    let target = if proxy_form {
        url.as_str()
    } else {
        url.path_and_query()
    };
    let _ = write!(out, "{} {target} HTTP/1.1\r\n", method.as_str());
    if headers.get("host").is_none() {
        let (host, port) = (url.host(), url.port());
        let (open, close) = if host.contains(':') {
            ("[", "]")
        } else {
            ("", "")
        };
        let _ = write!(out, "Host: {open}{host}{close}");
        if port != if url.scheme_is_https() { 443 } else { 80 } {
            let _ = write!(out, ":{port}");
        }
        out.extend_from_slice(b"\r\n");
    }
    for (name, value) in headers {
        if !matches!(name, "content-length" | "transfer-encoding") {
            let _ = write!(out, "{name}: {value}\r\n");
        }
    }
    match body {
        None => out.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
        // Methods with payload semantics say so even when the payload is empty (RFC 9110 §8.6).
        Some(0) if !matches!(method, Method::Post | Method::Put | Method::Patch) => {}
        Some(n) => {
            let _ = write!(out, "Content-Length: {n}\r\n");
        }
    }
    out.extend_from_slice(b"\r\n");
}

/// Appends `data` as one chunk. Empty data is skipped: a zero-length chunk ends the body.
pub(crate) fn encode_chunk(data: &[u8], out: &mut Vec<u8>) {
    if !data.is_empty() {
        let _ = write!(out, "{:x}\r\n", data.len());
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
}

/// Appends the chunk that ends a chunked body (no trailers).
pub(crate) fn encode_last_chunk(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0\r\n\r\n");
}

// ---------------------------------------------------------------- response head

/// A parsed response head.
#[derive(Debug)]
pub(crate) struct ResponseHead {
    /// The status code (1xx heads are returned too; the caller skips them).
    pub(crate) status: Status,
    /// Always [`Version::Http1`]; see `http10` for the minor version.
    pub(crate) version: Version,
    /// The server speaks HTTP/1.0: connections are not kept alive by default.
    pub(crate) http10: bool,
    /// The header fields, names lower-cased.
    pub(crate) headers: Headers,
}

/// Where the head at the front of `buf` ends (through its blank line, bare LF accepted).
fn head_end(buf: &[u8]) -> Result<Option<usize>, Error> {
    let end = memchr::memchr_iter(b'\n', buf).find_map(|at| match buf[at + 1..] {
        [b'\n', ..] => Some(at + 2),
        [b'\r', b'\n', ..] => Some(at + 3),
        _ => None,
    });
    match end {
        Some(end) if end <= MAX_HEAD => Ok(Some(end)),
        None if buf.len() <= MAX_HEAD => Ok(None),
        _ => Err(bad("http/1.1 response head too large")),
    }
}

/// `HTTP/1.x SP 3DIGIT [SP reason]`: `(is HTTP/1.0, status)`.
fn status_line(line: &[u8]) -> Result<(bool, Status), Error> {
    let [
        b'H',
        b'T',
        b'T',
        b'P',
        b'/',
        b'1',
        b'.',
        minor @ (b'0' | b'1'),
        b' ',
        a,
        b,
        c,
        tail @ ..,
    ] = line
    else {
        return Err(bad("http/1.1 status line"));
    };
    if ![a, b, c].iter().all(|d| d.is_ascii_digit()) || !matches!(tail, [] | [b' ', ..]) {
        return Err(bad("http/1.1 status code"));
    }
    let code = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
    let status = Status::try_from(code).map_err(|_| bad("http/1.1 status code"))?;
    Ok((*minor == b'0', status))
}

/// Optional whitespace (space, tab) trimmed from both ends.
fn trim(mut v: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = v {
        v = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = v {
        v = rest;
    }
    v
}

/// Parses the response head at the front of `buf`: `Ok(None)` needs more bytes, otherwise the
/// head and the bytes it took.
///
/// # Errors
/// [`Kind::Protocol`] for a head over [`MAX_HEAD`], a bad status line, an obsolete line fold,
/// whitespace before a colon, a bad field name or value (control bytes, invalid UTF-8) or more
/// than 256 fields.
pub(crate) fn parse_head(buf: &[u8]) -> Result<Option<(ResponseHead, usize)>, Error> {
    let Some(end) = head_end(buf)? else {
        return Ok(None);
    };
    let mut lines = (buf[..end].split(|&b| b == b'\n')).map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let (http10, status) = status_line(lines.next().unwrap_or_default())?;
    let mut headers = Headers::new();
    for (n, line) in lines.take_while(|l| !l.is_empty()).enumerate() {
        if n == MAX_FIELDS {
            return Err(bad("http/1.1 too many header fields"));
        }
        if matches!(line[0], b' ' | b'\t') {
            return Err(bad("http/1.1 obsolete line folding"));
        }
        let colon = memchr::memchr(b':', line).ok_or(bad("http/1.1 header without a colon"))?;
        let (name, value) = (&line[..colon], trim(&line[colon + 1..]));
        let (Ok(name), Ok(value)) = (str::from_utf8(name), str::from_utf8(value)) else {
            return Err(bad("http/1.1 header field"));
        };
        headers
            .append(name, value)
            .map_err(|_| bad("http/1.1 header field"))?;
    }
    let version = Version::Http1;
    Ok(Some((
        ResponseHead {
            status,
            version,
            http10,
            headers,
        },
        end,
    )))
}

// ---------------------------------------------------------------- framing

/// How a response body is delimited (RFC 9112 §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// No body: to a HEAD, a 1xx, 204 or 304, or `Content-Length: 0`.
    None,
    /// Exactly this many bytes.
    Length(u64),
    /// Chunked.
    Chunked,
    /// Until the server closes the connection (which is then never reusable).
    CloseDelimited,
}

/// The `Content-Length` of a response; repeated equal values collapse.
fn content_length(headers: &Headers) -> Result<Option<u64>, Error> {
    let mut len = None;
    for part in headers.get_all("content-length").flat_map(|v| v.split(',')) {
        let digits = part.trim_matches([' ', '\t']);
        let n = if digits.bytes().all(|b| b.is_ascii_digit()) {
            digits.parse().ok()
        } else {
            None
        };
        let n = n.ok_or(bad("http/1.1 invalid content-length"))?;
        if len.is_some_and(|l| l != n) {
            return Err(bad("http/1.1 conflicting content-length"));
        }
        len = Some(n);
    }
    Ok(len)
}

/// The framing of the response `head` to a request with `method`.
///
/// `Transfer-Encoding` wins over `Content-Length` (RFC 9112 §6.3), and only a lone `chunked` is
/// understood: any other transfer coding would hand the caller bytes still encoded.
///
/// # Errors
/// [`Kind::Protocol`] for an invalid or conflicting `Content-Length` or an unsupported transfer
/// coding.
pub(crate) fn framing(method: Method, head: &ResponseHead) -> Result<Framing, Error> {
    if method == Method::Head || matches!(head.status.get(), 100..=199 | 204 | 304) {
        return Ok(Framing::None);
    }
    if head.headers.get("transfer-encoding").is_some() {
        let mut coding = tokens(&head.headers, "transfer-encoding");
        let lone_chunked = coding
            .next()
            .is_some_and(|c| c.eq_ignore_ascii_case("chunked"));
        return if lone_chunked && coding.next().is_none() {
            Ok(Framing::Chunked)
        } else {
            Err(bad("http/1.1 unsupported transfer coding"))
        };
    }
    Ok(match content_length(&head.headers)? {
        Some(0) => Framing::None,
        Some(n) => Framing::Length(n),
        None => Framing::CloseDelimited,
    })
}

/// Whether the connection may carry another request after this response (RFC 9112 §9.3).
///
/// Never after both framings together, or `Transfer-Encoding` in HTTP/1.0: the framing may be a
/// smuggling attempt (RFC 9112 §6.1). A [`Framing::CloseDelimited`] body ends the connection
/// regardless.
pub(crate) fn keep_alive(head: &ResponseHead) -> bool {
    let h = &head.headers;
    let te = h.get("transfer-encoding").is_some();
    if (te && (head.http10 || h.get("content-length").is_some()))
        || has_token(h, "connection", "close")
    {
        return false;
    }
    !head.http10 || has_token(h, "connection", "keep-alive")
}

// ---------------------------------------------------------------- body

/// What [`Decoder::step`] found at the front of its input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Body bytes at this range of the input.
    Data(Range<usize>),
    /// Nothing more can be decoded without more input.
    Need,
    /// The body is complete; whatever follows belongs to the next response.
    Done,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Length(u64),
    Size,
    Data(u64),
    DataEnd,
    Trailers(usize),
    Close,
    Done,
}

/// The incremental body decoder; the same bytes in any split decode the same.
#[derive(Clone, Debug)]
pub(crate) struct Decoder(State);

impl Decoder {
    /// A decoder for a body framed as `framing`.
    pub(crate) fn new(framing: Framing) -> Self {
        Self(match framing {
            Framing::None | Framing::Length(0) => State::Done,
            Framing::Length(n) => State::Length(n),
            Framing::Chunked => State::Size,
            Framing::CloseDelimited => State::Close,
        })
    }

    /// Decodes from the front of `buf`: the step, and how many bytes of `buf` the caller must
    /// discard now (framing bytes, and the data a [`Step::Data`] range ends, are consumed).
    /// Call again after discarding until [`Step::Need`] or [`Step::Done`]. Chunk extensions
    /// and trailers are validated, bounded and dropped.
    ///
    /// # Errors
    /// [`Kind::Protocol`] for malformed chunked framing, a chunk-size line over 4 KiB or more
    /// than 64 KiB of trailers.
    pub(crate) fn step(&mut self, buf: &[u8]) -> Result<(Step, usize), Error> {
        let mut at = 0;
        loop {
            let rest = &buf[at..];
            match self.0 {
                State::Done => return Ok((Step::Done, at)),
                State::Close => {
                    return Ok(match rest.len() {
                        0 => (Step::Need, at),
                        n => (Step::Data(at..at + n), at + n),
                    });
                }
                State::Length(left) | State::Data(left) => {
                    let n = usize::try_from(left).map_or(rest.len(), |l| l.min(rest.len()));
                    if n == 0 {
                        return Ok((Step::Need, at));
                    }
                    let left = left - n as u64;
                    self.0 = match (self.0, left) {
                        (State::Length(_), 0) => State::Done,
                        (State::Length(_), _) => State::Length(left),
                        (_, 0) => State::DataEnd,
                        _ => State::Data(left),
                    };
                    return Ok((Step::Data(at..at + n), at + n));
                }
                State::Size => {
                    let Some(nl) = memchr::memchr(b'\n', rest) else {
                        return if rest.len() > MAX_CHUNK_LINE {
                            Err(bad("http/1.1 chunk size line too long"))
                        } else {
                            Ok((Step::Need, at))
                        };
                    };
                    if nl > MAX_CHUNK_LINE {
                        return Err(bad("http/1.1 chunk size line too long"));
                    }
                    self.0 = match chunk_size(&rest[..nl])? {
                        0 => State::Trailers(0),
                        n => State::Data(n),
                    };
                    at += nl + 1;
                }
                State::DataEnd => match rest {
                    [b'\r', b'\n', ..] => (self.0, at) = (State::Size, at + 2),
                    [b'\n', ..] => (self.0, at) = (State::Size, at + 1),
                    [] | [b'\r'] => return Ok((Step::Need, at)),
                    _ => return Err(bad("http/1.1 missing CRLF after chunk data")),
                },
                State::Trailers(seen) => {
                    let Some(nl) = memchr::memchr(b'\n', rest) else {
                        return if seen + rest.len() > MAX_TRAILERS {
                            Err(bad("http/1.1 trailers too large"))
                        } else {
                            Ok((Step::Need, at))
                        };
                    };
                    let blank = rest[..nl]
                        .strip_suffix(b"\r")
                        .unwrap_or(&rest[..nl])
                        .is_empty();
                    self.0 = if blank {
                        State::Done
                    } else if seen + nl + 1 > MAX_TRAILERS {
                        return Err(bad("http/1.1 trailers too large"));
                    } else {
                        State::Trailers(seen + nl + 1)
                    };
                    at += nl + 1;
                }
            }
        }
    }

    /// The connection ended. `clean_close`: the peer's own end, that is a TCP close of a plain
    /// connection or a TLS `close_notify`, as opposed to a bare TCP close under TLS, which
    /// anyone on the path may have forged.
    ///
    /// # Errors
    /// [`Kind::Protocol`] unless the body is complete, or close-delimited and cleanly closed
    /// (RFC 9112 §9.8: a forged close would pass a truncated body off as whole).
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the link layer's seam: one flag for how the connection ended"
    )]
    pub(crate) fn eof(&mut self, clean_close: bool) -> Result<(), Error> {
        match self.0 {
            State::Done => Ok(()),
            State::Close if clean_close => {
                self.0 = State::Done;
                Ok(())
            }
            State::Close => Err(bad(
                "tls closed without close_notify: the body may be truncated",
            )),
            _ => Err(bad(
                "http/1.1 connection closed before the body was complete",
            )),
        }
    }
}

/// The size of a chunk from its size line (no LF; a CR before it is dropped): hex digits, then
/// optional whitespace and `;extensions` (RFC 9112 §7.1).
fn chunk_size(line: &[u8]) -> Result<u64, Error> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let rest = trim(&line[digits..]);
    if digits == 0 || digits > 16 || !(rest.is_empty() || rest[0] == b';') {
        return Err(bad("http/1.1 chunk size"));
    }
    let hex = str::from_utf8(&line[..digits]).map_err(|_| bad("http/1.1 chunk size"))?;
    u64::from_str_radix(hex, 16).map_err(|_| bad("http/1.1 chunk size"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(s: &str) -> Result<ResponseHead, Error> {
        parse_head(s.as_bytes()).map(|h| h.expect("complete").0)
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        Headers::try_from(pairs).expect("valid")
    }

    fn with(status: u16, pairs: &[(&str, &str)]) -> ResponseHead {
        ResponseHead {
            status: Status::try_from(status).expect("status"),
            version: Version::Http1,
            http10: false,
            headers: headers(pairs),
        }
    }

    /// Decodes `input` fed `split()` bytes at a time; the body, and the bytes left over.
    fn decode(
        framing: Framing,
        input: &[u8],
        mut split: impl FnMut() -> usize,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let mut dec = Decoder::new(framing);
        let (mut buf, mut fed, mut out) = (Vec::new(), 0, Vec::new());
        loop {
            let (step, used) = dec.step(&buf)?;
            match &step {
                Step::Data(r) => out.extend_from_slice(&buf[r.clone()]),
                Step::Need if fed == input.len() => {
                    buf.drain(..used);
                    dec.eof(true)?;
                    return Ok((out, buf));
                }
                Step::Need if used == 0 => {
                    let n = split().clamp(1, input.len() - fed);
                    buf.extend_from_slice(&input[fed..fed + n]);
                    fed += n;
                }
                Step::Need => {}
                Step::Done => {
                    buf.drain(..used);
                    buf.extend_from_slice(&input[fed..]);
                    return Ok((out, buf));
                }
            }
            buf.drain(..used);
        }
    }

    #[test]
    fn parses_heads() {
        let h = head("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A:  b c \r\nx-a: d\r\n\r\nhello")
            .expect("head");
        assert_eq!(
            (h.status.get(), h.version, h.http10),
            (200, Version::Http1, false)
        );
        assert_eq!(h.headers.get_all("X-A").collect::<Vec<_>>(), ["b c", "d"]);
        let (h, used) = parse_head(b"HTTP/1.1 200 OK\r\nA: b\r\n\r\nbody")
            .expect("ok")
            .expect("complete");
        assert_eq!((h.headers.get("a"), used), (Some("b"), 25));
        let h = head("HTTP/1.0 204\n\n").expect("bare LF, no reason");
        assert_eq!((h.status.get(), h.http10), (204, true));
        assert_eq!(
            head("HTTP/1.1 100 Continue\r\n\r\n")
                .expect("1xx")
                .status
                .get(),
            100
        );
        let utf8 = head("HTTP/1.1 200 OK\r\nx: caf\u{e9}\r\n\r\n").expect("obs-text as UTF-8");
        assert_eq!(utf8.headers.get("x"), Some("caf\u{e9}"));
    }

    #[test]
    fn rejects_bad_heads() {
        for bad in [
            "HTTP/2 200 OK\r\n\r\n",
            "HTTP/1.2 200 OK\r\n\r\n",
            "HTTP/1.1 20 OK\r\n\r\n",
            "HTTP/1.1 200OK\r\n\r\n",
            "HTTP/1.1 099 x\r\n\r\n",
            "HTTP/1.1 2000 x\r\n\r\n",
            "HTTP/1.1 200 OK\r\n folded\r\n\r\n",
            "HTTP/1.1 200 OK\r\nname : v\r\n\r\n",
            "HTTP/1.1 200 OK\r\nno-colon\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\x01b\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\rb\r\n\r\n",
            "HTTP/1.1 200 OK\r\nx: a\0b\r\n\r\n",
            "HTTP/1.1 200 OK\r\n: v\r\n\r\n",
            "HTTP/1.1 200 OK\r\nbad name: v\r\n\r\n",
        ] {
            assert!(head(bad).is_err(), "{bad:?}");
        }
        assert!(
            parse_head(b"HTTP/1.1 200 OK\r\nx: \xff\r\n\r\n").is_err(),
            "invalid UTF-8"
        );
        let many = format!(
            "HTTP/1.1 200 OK\r\n{}\r\n",
            "a: b\r\n".repeat(MAX_FIELDS + 1)
        );
        assert!(head(&many).is_err(), "too many fields");
        let fits = format!("HTTP/1.1 200 OK\r\n{}\r\n", "a: b\r\n".repeat(MAX_FIELDS));
        assert!(head(&fits).is_ok());
    }

    #[test]
    fn heads_are_bounded() {
        let mut whole = b"HTTP/1.1 200 OK\r\nx: ".to_vec();
        whole.resize(MAX_HEAD, b'a');
        whole.extend_from_slice(b"\r\n\r\n");
        assert!(parse_head(&whole).is_err(), "too large, though complete");
        whole.drain(20..30);
        assert!(parse_head(&whole).expect("fits").is_some());
        assert!(
            parse_head(&vec![b'a'; MAX_HEAD + 1]).is_err(),
            "no end within the bound"
        );
        assert!(
            parse_head(&vec![b'a'; MAX_HEAD])
                .expect("may still come")
                .is_none()
        );
    }

    /// Every prefix of a head needs more; the whole head parses the same however it arrived.
    #[test]
    fn head_split_at_every_byte() {
        for text in [
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nA: b\r\n\r\n",
            "HTTP/1.0 204\n\n",
            "HTTP/1.1 200 OK\n\r\n",
            "HTTP/1.1 200 OK\r\nA:b\n\n",
        ] {
            let bytes = text.as_bytes();
            let (whole, used) = parse_head(bytes).expect("ok").expect("complete");
            assert_eq!(used, bytes.len(), "{text:?}");
            for end in 0..bytes.len() {
                assert!(
                    parse_head(&bytes[..end])
                        .expect("a prefix is not an error")
                        .is_none(),
                    "{text:?} at {end}"
                );
            }
            let mut tail = bytes.to_vec();
            tail.extend_from_slice(b"HTTP/1.1 500 next");
            let (again, used) = parse_head(&tail).expect("ok").expect("complete");
            assert_eq!((used, again.status), (bytes.len(), whole.status));
        }
    }

    #[test]
    fn framing_rules() {
        let f = |method, head: &ResponseHead| framing(method, head).ok();
        let get = Method::Get;
        assert_eq!(
            f(get, &with(200, &[("content-length", "10")])),
            Some(Framing::Length(10))
        );
        assert_eq!(
            f(get, &with(200, &[("content-length", "10, 10")])),
            Some(Framing::Length(10))
        );
        assert_eq!(
            f(get, &with(200, &[("content-length", "0")])),
            Some(Framing::None)
        );
        assert_eq!(
            f(get, &with(200, &[("transfer-encoding", "Chunked")])),
            Some(Framing::Chunked)
        );
        assert_eq!(
            f(
                get,
                &with(
                    200,
                    &[("transfer-encoding", "chunked"), ("content-length", "3")]
                )
            ),
            Some(Framing::Chunked),
            "Transfer-Encoding wins"
        );
        assert_eq!(
            f(Method::Head, &with(200, &[("content-length", "10")])),
            Some(Framing::None)
        );
        for status in [100, 101, 199, 204, 304] {
            assert_eq!(
                f(get, &with(status, &[("content-length", "10")])),
                Some(Framing::None)
            );
        }
        assert_eq!(f(get, &with(200, &[])), Some(Framing::CloseDelimited));
        assert_eq!(f(get, &with(404, &[])), Some(Framing::CloseDelimited));
    }

    /// Hostile framing fields: a smuggler's pick of which length is the real one is an error.
    #[test]
    fn hostile_framing_is_an_error() {
        for pairs in [
            &[("content-length", "1, 2")][..],
            &[("content-length", "10"), ("content-length", "11")],
            &[("content-length", "-1")],
            &[("content-length", "+1")],
            &[("content-length", "1 2")],
            &[("content-length", "0x10")],
            &[("content-length", "")],
            &[("content-length", "1,")],
            &[("content-length", "99999999999999999999")],
            &[("transfer-encoding", "gzip, chunked")],
            &[("transfer-encoding", "chunked, gzip")],
            &[("transfer-encoding", "gzip")],
            &[("transfer-encoding", "chunked, chunked")],
            &[
                ("transfer-encoding", "chunked"),
                ("transfer-encoding", "chunked"),
            ],
            &[("transfer-encoding", "identity")],
            &[("transfer-encoding", "")],
        ] {
            assert!(
                framing(Method::Get, &with(200, pairs)).is_err(),
                "{pairs:?}"
            );
        }
        assert_eq!(
            framing(
                Method::Get,
                &with(200, &[("content-length", "18446744073709551615")])
            )
            .ok(),
            Some(Framing::Length(u64::MAX))
        );
    }

    #[test]
    fn keeps_alive() {
        let ka = |http10, pairs: &[(&str, &str)]| {
            keep_alive(&ResponseHead {
                http10,
                ..with(200, pairs)
            })
        };
        assert!(ka(false, &[]));
        assert!(!ka(false, &[("connection", "Keep-Alive, close")]));
        assert!(!ka(false, &[("connection", "CLOSE")]));
        assert!(!ka(true, &[]));
        assert!(ka(true, &[("connection", "keep-alive")]));
        assert!(ka(false, &[("transfer-encoding", "chunked")]));
        assert!(
            !ka(
                false,
                &[("transfer-encoding", "chunked"), ("content-length", "3")]
            ),
            "both framings"
        );
        assert!(
            !ka(
                true,
                &[
                    ("transfer-encoding", "chunked"),
                    ("connection", "keep-alive")
                ]
            ),
            "TE in 1.0"
        );
    }

    #[test]
    fn chunked_any_split() {
        let wire =
            b"5;ext=1\r\nhello\r\n6 ; a=\"b\"\r\n world\r\n0\r\nTrailer: x\r\nT2: y\r\n\r\nNEXT";
        for step in 1..=wire.len() {
            let (body, left) = decode(Framing::Chunked, wire, || step).expect("decode");
            assert_eq!(body, b"hello world", "split {step}");
            assert_eq!(left, b"NEXT", "pipelined bytes left, split {step}");
        }
        let (body, left) = decode(Framing::Chunked, b"5\nhello\n0\n\n", || 3).expect("bare LF");
        assert_eq!(
            (body.as_slice(), left.as_slice()),
            (&b"hello"[..], &b""[..])
        );
        let (body, left) = decode(Framing::Length(3), b"abcdef", || 1).expect("length");
        assert_eq!(
            (body.as_slice(), left.as_slice()),
            (&b"abc"[..], &b"def"[..])
        );
        let (body, _) = decode(Framing::CloseDelimited, b"abcdef", || 2).expect("close");
        assert_eq!(body, b"abcdef");
        let (body, left) = decode(Framing::None, b"next", || 2).expect("none");
        assert!(body.is_empty() && left == b"next");
    }

    #[test]
    fn hostile_chunked_input_is_an_error() {
        let long = format!("5;{}\r\nhello\r\n0\r\n\r\n", "x".repeat(MAX_CHUNK_LINE));
        let trailers = format!("0\r\n{}\r\n", "T: v\r\n".repeat(MAX_TRAILERS / 6 + 1));
        for bad in [
            &b"x\r\n"[..],
            b"\r\n",
            b";ext\r\n",
            b"5\r\nhelloXX",
            b"5\r\nhello\rX",
            b"10000000000000000\r\n",
            b"ffffffffffffffffff\r\n",
            b"0000000000000000005\r\n",
            b"5 x\r\n",
            b"-5\r\n",
            b"+5\r\n",
            b"0x5\r\n",
            long.as_bytes(),
            trailers.as_bytes(),
        ] {
            assert!(
                decode(Framing::Chunked, bad, || 7).is_err(),
                "{:?}",
                String::from_utf8_lossy(&bad[..bad.len().min(40)])
            );
        }
        // A chunk the size of the address space is not allocated or waited for: it streams.
        let mut dec = Decoder::new(Framing::Chunked);
        assert_eq!(
            dec.step(b"ffffffffffffffff\r\nabc").expect("size"),
            (Step::Data(18..21), 21)
        );
        // No newline in a bounded line: wait; past the bound: fail, even without one.
        assert_eq!(
            Decoder::new(Framing::Chunked).step(b"5").expect("wait"),
            (Step::Need, 0)
        );
        assert!(
            Decoder::new(Framing::Chunked)
                .step(&vec![b'5'; MAX_CHUNK_LINE + 1])
                .is_err()
        );
    }

    #[test]
    fn truncation_and_close() {
        for (framing, input) in [
            (Framing::Length(10), &b"abc"[..]),
            (Framing::Chunked, b"5\r\nhel"),
            (Framing::Chunked, b"5\r\nhello\r\n"),
        ] {
            assert!(decode(framing, input, || 1).is_err(), "{framing:?}");
        }
        let mut dec = Decoder::new(Framing::CloseDelimited);
        assert_eq!(dec.step(b"ab").expect("data"), (Step::Data(0..2), 2));
        assert!(dec.eof(false).is_err(), "a bare close under TLS");
        let mut dec = Decoder::new(Framing::CloseDelimited);
        assert!(dec.eof(true).is_ok(), "close_notify, or plain TCP");
        assert_eq!(dec.step(b"").expect("done"), (Step::Done, 0));
        let mut dec = Decoder::new(Framing::Length(2));
        assert_eq!(dec.step(b"ab").expect("data"), (Step::Data(0..2), 2));
        assert_eq!(dec.step(b"").expect("done"), (Step::Done, 0));
        assert!(dec.eof(false).is_ok(), "complete by its length");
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
            let input: Vec<u8> = (0..rnd() % 64)
                .map(|_| alphabet[(rnd() % alphabet.len() as u64) as usize])
                .collect();
            let _ = decode(Framing::Chunked, &input, || (rnd() % 7) as usize);
            let _ = parse_head(&input);
        }
    }

    #[test]
    fn encodes_requests() {
        let url = |s: &str| s.parse::<Url>().expect("url");
        let text = |method, url: &Url, proxy, h: &Headers, body| {
            let mut out = Vec::new();
            encode_head(method, url, proxy, h, body, &mut out);
            String::from_utf8(out).expect("utf8")
        };
        let h = headers(&[
            ("user-agent", "t/1"),
            ("content-length", "999"),
            ("transfer-encoding", "x"),
        ]);
        assert_eq!(
            text(Method::Post, &url("http://h:8080/p?q"), false, &h, Some(3)),
            "POST /p?q HTTP/1.1\r\nHost: h:8080\r\nuser-agent: t/1\r\nContent-Length: 3\r\n\r\n"
        );
        let none = Headers::new();
        assert_eq!(
            text(Method::Get, &url("https://h"), false, &none, Some(0)),
            "GET / HTTP/1.1\r\nHost: h\r\n\r\n"
        );
        assert_eq!(
            text(Method::Get, &url("http://h/x"), true, &none, Some(0)),
            "GET http://h/x HTTP/1.1\r\nHost: h\r\n\r\n"
        );
        assert_eq!(
            text(
                Method::Put,
                &url("https://[::1]:443/a"),
                false,
                &headers(&[("host", "other")]),
                None
            ),
            "PUT /a HTTP/1.1\r\nhost: other\r\nTransfer-Encoding: chunked\r\n\r\n"
        );
        assert_eq!(
            text(
                Method::Post,
                &url("https://[::1]:8443/"),
                false,
                &none,
                Some(0)
            ),
            "POST / HTTP/1.1\r\nHost: [::1]:8443\r\nContent-Length: 0\r\n\r\n"
        );
        let mut out = Vec::new();
        encode_chunk(b"", &mut out);
        encode_chunk(b"hello world!", &mut out);
        encode_last_chunk(&mut out);
        assert_eq!(out, b"c\r\nhello world!\r\n0\r\n\r\n");
        let (body, left) = decode(Framing::Chunked, &out, || 5).expect("round trip");
        assert_eq!((body.as_slice(), left.len()), (&b"hello world!"[..], 0));
    }
}
